use anyhow::{Context, Result};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt,
    model::{
        CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, ProtocolVersion,
    },
    transport::{
        StreamableHttpClientTransport,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Example: connect to Floo, a remote MCP server, over Streamable HTTP.
///
/// Floo - build and run production web apps with your agent: hosting,
/// Postgres, auth, scheduled jobs and storage, managed through MCP.
/// Docs: https://getfloo.com/docs/guides/mcp
///
/// The server is hosted, so there is nothing to run locally. It authenticates
/// with a Floo API key sent as a Bearer token:
///
/// ```sh
/// export FLOO_KEY=<your Floo API key>
/// cargo run -p mcp-client-examples --example clients_floo_streamable_http
/// ```
///
/// Set `FLOO_MCP_URL` to override the server URL
/// (default: `https://api.getfloo.com/mcp`). Floo also supports OAuth; see
/// `auth/oauth_client.rs` for the interactive flow.
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| format!("info,{}=debug", env!("CARGO_CRATE_NAME")).into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let api_key = std::env::var("FLOO_KEY")
        .context("set the FLOO_KEY environment variable to your Floo API key")?;
    let uri = std::env::var("FLOO_MCP_URL")
        .unwrap_or_else(|_| "https://api.getfloo.com/mcp".to_string());

    // `auth_header` takes the bare token; the transport sends it as
    // `Authorization: Bearer <token>`.
    let config = StreamableHttpClientTransportConfig::with_uri(uri).auth_header(api_key);
    let transport = StreamableHttpClientTransport::from_config(config);
    let client_info = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("floo-client", "0.0.1"),
    );
    let client = client_info
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        )
        .await
        .inspect_err(|e| {
            tracing::error!("client error: {:?}", e);
        })?;

    let server_info = client.peer_info();
    tracing::info!("Connected to server: {server_info:#?}");

    // Discover the tools Floo exposes (list_orgs, list_apps, create_app,
    // plan_deploy, list_deploys, get_logs, set_env_var, and more).
    let tools = client.peer().list_all_tools().await?;
    println!("Available tools ({}):", tools.len());
    for tool in &tools {
        println!(
            "  - {} ({})",
            tool.name,
            tool.description.as_deref().unwrap_or_default()
        );
    }

    // Make a first read-only call if the server offers it.
    if tools.iter().any(|tool| tool.name == "list_orgs") {
        let tool_result = client
            .call_tool(CallToolRequestParams::new("list_orgs"))
            .await?;
        tracing::info!("Tool result: {tool_result:#?}");
    }
    client.cancel().await?;
    Ok(())
}
