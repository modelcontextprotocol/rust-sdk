//! An MCP client compiled to `wasm32-wasip3`, talking to a remote server over
//! Streamable HTTP through the `wasi:http` p3 client.

mod http_client;
mod support;

use std::{future::Future, pin::pin};

use futures::future::{Either, select};
use http_client::WasiHttpClient;
use rmcp::{
    ClientLifecycleMode, ClientServiceExt,
    model::{
        CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation, ProtocolVersion,
    },
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use tracing_subscriber::EnvFilter;
use wasip3::clocks::monotonic_clock;

struct Component;

wasip3::cli::command::export!(Component);

impl wasip3::exports::cli::run::Guest for Component {
    async fn run() -> Result<(), ()> {
        tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
            )
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .init();
        drive(async {
            if let Err(error) = run_client().await {
                eprintln!("error: {error:#}");
                return Err(());
            }
            Ok(())
        })
        .await
    }
}

/// How often the tokio runtime is ticked while the guest waits for the host.
const TICK: u64 = 5_000_000; // 5 ms in nanoseconds

/// Run `future` together with the tasks rmcp spawns on tokio.
///
/// The guest is driven by the component-model executor, and a tokio runtime
/// cannot block it to wait for host events (`block_on` would park the only
/// thread and nothing could ever wake it). Instead the runtime is ticked
/// cooperatively: `block_on(yield_now())` runs the ready tasks and expired
/// timers once and returns, then the guest yields to the host, which delivers
/// `wasi:http` events. Tokio tasks that await `wasi:http` futures are woken by
/// those events and run on the next tick.
async fn drive<F: Future>(future: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("tokio runtime");
    let _guard = runtime.enter();
    let mut future = pin!(future);
    loop {
        runtime.block_on(tokio::task::yield_now());
        let tick = pin!(monotonic_clock::wait_for(TICK));
        if let Either::Left((output, _)) = select(future.as_mut(), tick).await {
            return output;
        }
    }
}

async fn run_client() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("MCP_URL").unwrap_or_else(|_| "http://127.0.0.1:8000/mcp".into());
    println!("connecting to {url}");

    let transport = StreamableHttpClientTransport::with_client(
        WasiHttpClient,
        StreamableHttpClientTransportConfig::with_uri(url),
    );
    let client_info = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("wasip3-mcp-client", env!("CARGO_PKG_VERSION")),
    );
    // Start with `server/discover` and fall back to `initialize` for servers
    // that predate it.
    let client = client_info
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        )
        .await?;
    if let Some(info) = client.peer_info() {
        println!("protocol: {}", info.protocol_version);
        if let Some(server) = &info.server_info {
            println!("server: {} {}", server.name, server.version);
        }
    }

    let tools = client.list_all_tools().await?;
    for tool in &tools {
        println!("tool: {}", tool.name);
    }
    if let Some(tool) = tools.iter().find(|t| t.name == "increment") {
        let result = client
            .call_tool(CallToolRequestParams::new(tool.name.clone()))
            .await?;
        println!("{} -> {result:?}", tool.name);
    }
    client.cancel().await?;
    Ok(())
}
