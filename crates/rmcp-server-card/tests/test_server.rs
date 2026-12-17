use std::time::Duration;

use axum::{Router, body::Body};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use rmcp::model::Implementation;
use rmcp_server_card::{
    AiCatalog, CatalogEntry, Remote, SERVER_CARD_MEDIA_TYPE, ServerCard,
    catalog::{AI_CATALOG_MEDIA_TYPE, AI_CATALOG_WELL_KNOWN_PATH},
    server::DiscoveryService,
};
use serde_json::Value;
use tower_service::Service;

fn card() -> ServerCard {
    ServerCard::new("com.example/weather", "1.2.0", "Forecasts by city")
        .with_remote(Remote::streamable_http("https://mcp.example.com/mcp"))
}

fn with_if_none_match(value: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(value).unwrap());
    headers
}

async fn body_bytes(body: http_body_util::Full<bytes::Bytes>) -> bytes::Bytes {
    body.collect().await.unwrap().to_bytes()
}

#[tokio::test]
async fn get_serves_the_card_with_discovery_headers() {
    let service = DiscoveryService::server_card(&card()).unwrap();
    let response = service.respond(&Method::GET, &HeaderMap::new());

    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], SERVER_CARD_MEDIA_TYPE);
    assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=3600");
    assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert_eq!(headers[header::ACCESS_CONTROL_EXPOSE_HEADERS], "ETag");
    let etag = headers[header::ETAG].to_str().unwrap();
    assert!(etag.starts_with('"') && etag.ends_with('"') && etag.len() == 66);

    let body = body_bytes(response.into_body()).await;
    assert_eq!(ServerCard::from_json(&body).unwrap(), card());
}

#[tokio::test]
async fn head_sends_headers_without_a_body() {
    let service = DiscoveryService::server_card(&card()).unwrap();
    let response = service.respond(&Method::HEAD, &HeaderMap::new());
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH],
        service.body().len().to_string()
    );
    assert!(body_bytes(response.into_body()).await.is_empty());
}

#[tokio::test]
async fn matching_etags_get_not_modified() {
    let service = DiscoveryService::server_card(&card()).unwrap();
    let etag = service.respond(&Method::GET, &HeaderMap::new()).headers()[header::ETAG]
        .to_str()
        .unwrap()
        .to_owned();

    for value in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
        "*".to_owned(),
    ] {
        let response = service.respond(&Method::GET, &with_if_none_match(&value));
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED, "{value}");
        assert_eq!(response.headers()[header::ETAG], etag.as_str());
        assert!(body_bytes(response.into_body()).await.is_empty());
    }

    let stale = service.respond(&Method::GET, &with_if_none_match("\"stale\""));
    assert_eq!(stale.status(), StatusCode::OK);
}

#[test]
fn preflight_and_other_methods() {
    let service = DiscoveryService::server_card(&card()).unwrap();

    let preflight = service.respond(&Method::OPTIONS, &HeaderMap::new());
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "*"
    );
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
        "GET"
    );
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
        "Content-Type, If-None-Match"
    );

    let post = service.respond(&Method::POST, &HeaderMap::new());
    assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
}

#[test]
fn max_age_is_configurable() {
    let service = DiscoveryService::server_card(&card())
        .unwrap()
        .with_max_age(Duration::from_secs(60));
    let response = service.respond(&Method::GET, &HeaderMap::new());
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=60"
    );
}

#[test]
fn invalid_documents_are_refused() {
    let card = ServerCard::new("weather", "^1", "Forecasts");
    let errors = DiscoveryService::server_card(&card).unwrap_err();
    assert_eq!(errors.errors.len(), 2);

    let mut catalog = AiCatalog::new(Vec::new());
    catalog.spec_version = "one".to_owned();
    assert!(DiscoveryService::ai_catalog(&catalog).is_err());
}

#[test]
fn cards_built_from_server_info_keep_its_identity() {
    let mut info = Implementation::new("weather-server", "1.2.0");
    info.title = Some("Weather".to_owned());
    info.description = Some("Forecasts by city".to_owned());
    info.website_url = Some("https://example.com".to_owned());

    let card = ServerCard::from_implementation("com.example/weather", &info);
    card.validate().unwrap();
    assert_eq!(card.name, "com.example/weather");
    assert_eq!(card.version, "1.2.0");
    assert_eq!(card.title.as_deref(), Some("Weather"));
    assert_eq!(card.website_url.as_deref(), Some("https://example.com"));

    info.description = None;
    let card = ServerCard::from_implementation("com.example/weather", &info);
    assert!(card.validate().is_err());
}

#[tokio::test]
async fn mounts_on_an_axum_router() {
    let card = card();
    let catalog = AiCatalog::new(vec![
        CatalogEntry::server_card_at(&card.name, "/mcp/server-card").unwrap(),
    ]);
    let mut router = Router::new()
        .route_service(
            "/mcp/server-card",
            DiscoveryService::server_card(&card).unwrap(),
        )
        .route_service(
            AI_CATALOG_WELL_KNOWN_PATH,
            DiscoveryService::ai_catalog(&catalog).unwrap(),
        );

    let request = Request::get(AI_CATALOG_WELL_KNOWN_PATH)
        .body(Body::empty())
        .unwrap();
    let response = router.call(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        AI_CATALOG_MEDIA_TYPE
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let served: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        served["entries"][0]["identifier"],
        "urn:air:example.com:mcp:weather"
    );

    let request = Request::get("/mcp/server-card")
        .body(Body::empty())
        .unwrap();
    let response = router.call(request).await.unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(ServerCard::from_json(&body).unwrap(), card);
}
