//! Discovers the MCP servers a host advertises through its AI Catalog,
//! connects to the first one, and checks its Server Card against what the
//! live server reports.
//!
//! Start `cargo run -p mcp-server-examples --example servers_server_card_streamhttp`,
//! then run this example, optionally passing another host:
//! `cargo run -p mcp-client-examples --example clients_server_card_discovery -- http://localhost:8000`

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use rmcp::{
    ServiceExt,
    model::{ClientCapabilities, ClientConfig, Implementation},
    transport::StreamableHttpClientTransport,
};
use rmcp_server_card::{RemoteTransport, client::DiscoveryClient};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".to_string().into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "http://localhost:8000".to_owned());

    let discovery = DiscoveryClient::new()?.discover(&host).await?;
    tracing::info!("catalog at {}", discovery.catalog_url);
    for entry in &discovery.entries {
        match &entry.card {
            Ok(fetched) => tracing::info!(
                "{}: {} ({})",
                entry.identifier,
                fetched.card.title.as_deref().unwrap_or(&fetched.card.name),
                fetched.card.description
            ),
            Err(error) => tracing::warn!("{}: {error}", entry.identifier),
        }
    }

    let fetched = discovery
        .entries
        .into_iter()
        .find_map(|entry| entry.card.ok())
        .context("the catalog lists no usable Server Card")?;
    let remote = fetched
        .card
        .remotes
        .iter()
        .find(|remote| remote.transport == RemoteTransport::StreamableHttp)
        .context("the card has no streamable HTTP endpoint")?;

    // A real client would ask the user for the values the card declares.
    let resolved = remote.resolve(&BTreeMap::new())?;
    if !resolved.headers.is_empty() {
        bail!("this example does not send headers; the card asks for some");
    }

    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("server-card-discovery", "0.0.1"),
    )
    .serve(StreamableHttpClientTransport::from_uri(
        resolved.url.as_str(),
    ))
    .await?;

    let peer = client.peer_info().context("the server sent no peer info")?;
    match &peer.server_info {
        Some(server_info) => {
            let mismatches =
                fetched
                    .card
                    .reconcile(server_info, &peer.protocol_version, Some(remote));
            if mismatches.is_empty() {
                tracing::info!("the Server Card matches the live server");
            }
            for mismatch in mismatches {
                tracing::warn!(
                    "card says {} = {:?}, server says {:?}",
                    mismatch.field,
                    mismatch.card,
                    mismatch.live
                );
            }
        }
        None => tracing::info!("the server did not report serverInfo"),
    }

    let tools = client.list_tools(Default::default()).await?;
    tracing::info!(
        "tools: {:?}",
        tools
            .tools
            .iter()
            .map(|tool| &tool.name)
            .collect::<Vec<_>>()
    );
    client.cancel().await?;
    Ok(())
}
