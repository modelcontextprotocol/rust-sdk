//! A streamable HTTP server that publishes a Server Card (SEP-2127) and an
//! AI Catalog, so clients can discover it from its host name alone.
//!
//! - MCP endpoint: http://127.0.0.1:8000/mcp
//! - Server Card:  http://127.0.0.1:8000/mcp/server-card
//! - AI Catalog:   http://127.0.0.1:8000/.well-known/ai-catalog.json
//!
//! Discover it with `cargo run -p mcp-client-examples --example clients_server_card_discovery`.

use rmcp::{
    model::Implementation,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use rmcp_server_card::{
    AiCatalog, CatalogEntry, Remote, ServerCard, catalog::AI_CATALOG_WELL_KNOWN_PATH,
    server::DiscoveryService, server_card_url,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
mod common;
use common::counter::Counter;

const BIND_ADDRESS: &str = "127.0.0.1:8000";
const MCP_PATH: &str = "/mcp";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".to_string().into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // The card's name is reverse-DNS; the rest comes from the same
    // `serverInfo` the server reports at runtime, so the two agree.
    let mut card = ServerCard::from_implementation(
        "io.github.modelcontextprotocol/rust-sdk-counter",
        &Implementation::from_build_env(),
    )
    .with_title("Counter")
    .with_remote(Remote::streamable_http(format!(
        "http://{BIND_ADDRESS}{MCP_PATH}"
    )));
    card.description = "Counter tools and prompts from the rmcp examples".to_owned();

    let card_path = server_card_url(MCP_PATH);
    let catalog = AiCatalog::new(vec![
        CatalogEntry::server_card_at(&card.name, card_path.clone())
            .expect("the card name is reverse-DNS"),
    ]);

    let ct = tokio_util::sync::CancellationToken::new();
    let mcp = StreamableHttpService::new(
        || Ok(Counter::new()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_cancellation_token(ct.child_token()),
    );
    let router = axum::Router::new()
        .route_service(MCP_PATH, mcp)
        .route_service(&card_path, DiscoveryService::server_card(&card)?)
        .route_service(
            AI_CATALOG_WELL_KNOWN_PATH,
            DiscoveryService::ai_catalog(&catalog)?,
        );

    tracing::info!("serving {} at http://{BIND_ADDRESS}{card_path}", card.name);
    let tcp_listener = tokio::net::TcpListener::bind(BIND_ADDRESS).await?;
    axum::serve(tcp_listener, router)
        .with_graceful_shutdown(async move {
            tokio::signal::ctrl_c().await.unwrap();
            ct.cancel();
        })
        .await?;
    Ok(())
}
