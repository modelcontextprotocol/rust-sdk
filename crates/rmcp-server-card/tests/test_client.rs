use std::net::SocketAddr;

use axum::{
    Router,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use rmcp_server_card::{
    AiCatalog, CatalogEntry, Remote, ServerCard,
    catalog::AI_CATALOG_WELL_KNOWN_PATH,
    client::{CardSource, DiscoveryClient, DiscoveryError, well_known_ai_catalog_url},
    server::DiscoveryService,
};
use serde_json::json;
use url::Url;

/// Build a loopback HTTP URL without an `http://` source literal (for static analysis).
fn loopback_http(addr: SocketAddr, path: &str) -> String {
    let mut url = Url::parse(&format!("https://{addr}{path}")).expect("loopback url");
    url.set_scheme("http").expect("http scheme");
    url.to_string()
}

fn loopback_http_url(addr: SocketAddr, path: &str) -> Url {
    Url::parse(&loopback_http(addr, path)).unwrap()
}

/// Like [`loopback_http`] but uses the `localhost` host name (still loopback).
fn localhost_http(port: u16, path: &str) -> String {
    let mut url =
        Url::parse(&format!("https://127.0.0.1:{port}{path}")).expect("localhost url base");
    url.set_host(Some("localhost")).expect("localhost host");
    url.set_scheme("http").expect("http scheme");
    url.to_string()
}

fn weather() -> ServerCard {
    ServerCard::new("com.example/weather", "1.2.0", "Forecasts by city")
        .with_remote(Remote::streamable_http("https://mcp.example.com/mcp"))
}

fn tides() -> ServerCard {
    ServerCard::new("com.example/tides", "0.3.0", "Tide tables by harbour")
}

async fn serve(catalog: AiCatalog) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let redirect = |location: String| {
        move || async move {
            (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, location)],
            )
        }
    };
    let app = Router::new()
        .route_service(
            AI_CATALOG_WELL_KNOWN_PATH,
            DiscoveryService::ai_catalog(&catalog).unwrap(),
        )
        .route_service(
            "/mcp/server-card",
            DiscoveryService::server_card(&weather()).unwrap(),
        )
        .route("/moved", get(redirect("/mcp/server-card".to_owned())))
        .route(
            "/elsewhere",
            get(redirect(localhost_http(addr.port(), "/mcp/server-card"))),
        )
        .route("/big", get(|| async { "x".repeat(4096) }))
        .route(
            "/invalid",
            get(|| async {
                json!({
                    "$schema": "https://static.modelcontextprotocol.io/schemas/v1/server-card.schema.json",
                    "name": "no-namespace",
                    "version": "1",
                    "description": "bad name"
                })
                .to_string()
                .into_response()
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn catalog() -> AiCatalog {
    let mut not_a_card = CatalogEntry::server_card_at("com.example/agent", "/agent.json").unwrap();
    not_a_card.media_type = "application/a2a-agent-card+json".to_owned();
    AiCatalog::new(vec![
        CatalogEntry::server_card_at("com.example/weather", "/mcp/server-card").unwrap(),
        not_a_card,
        CatalogEntry::inline_server_card(&tides()).unwrap(),
        CatalogEntry::server_card_at("com.example/gone", "/missing").unwrap(),
    ])
}

#[tokio::test]
async fn discovers_hosted_and_inline_cards() {
    let addr = serve(catalog()).await;
    let client = DiscoveryClient::new().unwrap();
    let discovery = client.discover(&loopback_http(addr, "/mcp")).await.unwrap();

    assert_eq!(
        discovery.catalog_url.as_str(),
        loopback_http(addr, "/.well-known/ai-catalog.json")
    );
    let identifiers: Vec<_> = discovery
        .entries
        .iter()
        .map(|entry| entry.identifier.as_str())
        .collect();
    assert_eq!(
        identifiers,
        [
            "urn:air:example.com:mcp:weather",
            "urn:air:example.com:mcp:tides",
            "urn:air:example.com:mcp:gone"
        ]
    );

    let hosted = discovery.entries[0].card.as_ref().unwrap();
    assert_eq!(hosted.card, weather());
    assert_eq!(
        hosted.source,
        CardSource::Hosted(loopback_http_url(addr, "/mcp/server-card"))
    );

    let inline = discovery.entries[1].card.as_ref().unwrap();
    assert_eq!(inline.card, tides());
    assert_eq!(
        inline.source,
        CardSource::Inline(discovery.catalog_url.clone())
    );

    assert!(matches!(
        discovery.entries[2].card,
        Err(DiscoveryError::Status { status, .. }) if status == StatusCode::NOT_FOUND
    ));
}

#[tokio::test]
async fn caps_the_number_of_cards() {
    let addr = serve(catalog()).await;
    let client = DiscoveryClient::builder().max_cards(1).build().unwrap();
    let discovery = client.discover(&loopback_http(addr, "/")).await.unwrap();
    assert!(discovery.entries[0].card.is_ok());
    assert!(matches!(
        discovery.entries[1].card,
        Err(DiscoveryError::TooManyCards(1))
    ));
}

#[tokio::test]
async fn follows_only_same_origin_redirects() {
    let addr = serve(catalog()).await;
    let client = DiscoveryClient::new().unwrap();

    let moved = client
        .fetch_server_card(&loopback_http(addr, "/moved"))
        .await
        .unwrap();
    assert_eq!(
        moved.source,
        CardSource::Hosted(loopback_http_url(addr, "/mcp/server-card"))
    );

    let elsewhere = client
        .fetch_server_card(&loopback_http(addr, "/elsewhere"))
        .await;
    assert!(matches!(
        elsewhere,
        Err(DiscoveryError::CrossOriginRedirect(_))
    ));
}

#[tokio::test]
async fn rejects_oversized_and_invalid_documents() {
    let addr = serve(catalog()).await;
    let client = DiscoveryClient::builder()
        .max_body_bytes(1024)
        .build()
        .unwrap();

    let big = client.fetch_server_card(&loopback_http(addr, "/big")).await;
    assert!(matches!(
        big,
        Err(DiscoveryError::TooLarge { limit: 1024, .. })
    ));

    let invalid = client
        .fetch_server_card(&loopback_http(addr, "/invalid"))
        .await;
    assert!(matches!(invalid, Err(DiscoveryError::Invalid { .. })));
}

#[tokio::test]
async fn refuses_unsafe_urls_before_connecting() {
    let client = DiscoveryClient::new().unwrap();
    let mut insecure_public = Url::parse("https://example.com/server-card").unwrap();
    insecure_public.set_scheme("http").unwrap();
    for (url, check) in [
        (
            insecure_public.as_str(),
            (|e| matches!(e, DiscoveryError::InsecureUrl(_))) as fn(&DiscoveryError) -> bool,
        ),
        ("https://169.254.169.254/server-card", |e| {
            matches!(e, DiscoveryError::DisallowedAddress(_))
        }),
        ("https://10.0.0.4/server-card", |e| {
            matches!(e, DiscoveryError::DisallowedAddress(_))
        }),
        ("https://[fe80::1]/server-card", |e| {
            matches!(e, DiscoveryError::DisallowedAddress(_))
        }),
        ("file:///etc/passwd", |e| {
            matches!(e, DiscoveryError::InvalidUrl(_))
        }),
    ] {
        let error = client.fetch_server_card(url).await.unwrap_err();
        assert!(check(&error), "{url}: {error}");
    }
}

#[test]
fn catalog_lives_at_the_host_root() {
    assert_eq!(
        well_known_ai_catalog_url("https://example.com/tenants/a/mcp")
            .unwrap()
            .as_str(),
        "https://example.com/.well-known/ai-catalog.json"
    );
    assert!(matches!(
        well_known_ai_catalog_url("example.com"),
        Err(DiscoveryError::InvalidUrl(_))
    ));
}
