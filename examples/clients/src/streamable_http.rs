use anyhow::Result;
use clap::Parser;
use rmcp::{
    ClientLifecycleMode, ClientServiceExt,
    model::{
        CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, JsonObject,
        ProtocolVersion,
    },
    transport::StreamableHttpClientTransport,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser)]
struct Args {
    /// MCP server URL
    #[arg(default_value = "http://localhost:8000/mcp")]
    url: String,

    /// Tool to call after listing the tools
    #[arg(long)]
    tool: Option<String>,

    /// Tool arguments as a JSON object
    #[arg(long, requires = "tool", value_parser = |s: &str| serde_json::from_str::<JsonObject>(s))]
    arguments: Option<JsonObject>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| format!("info,{}=debug", env!("CARGO_CRATE_NAME")).into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
    let args = Args::parse();
    let transport = StreamableHttpClientTransport::from_uri(args.url);
    let client_info = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("streamable-http-client", "0.0.1"),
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

    let tools = client.list_all_tools().await?;
    tracing::info!("Available tools: {tools:#?}");

    if let Some(tool) = args.tool {
        let params =
            CallToolRequestParams::new(tool).with_arguments(args.arguments.unwrap_or_default());
        let tool_result = client.call_tool(params).await?;
        tracing::info!("Tool result: {tool_result:#?}");
    }
    client.cancel().await?;
    Ok(())
}
