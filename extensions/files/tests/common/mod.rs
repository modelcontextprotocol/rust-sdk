//! In-memory MCP transport with real loopback HTTP transfers.
use std::sync::{Arc, Mutex};

use mcp_example_files::{ID, Storage, client_transport};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, ServerHandler, Service, ServiceExt,
    extension::{Client, Extension, Server},
    model::ProtocolVersion,
    service::RunningService,
};
use serde_json::Value;
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf, duplex, split,
};

pub type Trace = Arc<Mutex<Vec<Value>>>;
pub type Result<T = (), E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

// Record the JSON actually sent and optionally inject a bad response.
async fn relay(
    rx: ReadHalf<DuplexStream>,
    mut tx: WriteHalf<DuplexStream>,
    trace: Trace,
    edit: fn(&mut Value),
) {
    let mut lines = BufReader::new(rx).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut message: Value = serde_json::from_str(&line).unwrap();
        if message["result"]["resultType"] == "input_required"
            || message["result"].get("structuredContent").is_some()
            || message["result"]["_meta"][ID].get("downloads").is_some()
        {
            edit(&mut message["result"]);
        }
        let frame = format!("{message}\n");
        trace.lock().unwrap().push(message);
        if tx.write_all(frame.as_bytes()).await.is_err() {
            break;
        }
    }
}

pub async fn connect_to(
    tools: impl ServerHandler,
    store: &Storage,
    extension: Option<Extension<RoleClient>>,
    edit: fn(&mut Value),
) -> Result<(RunningService<RoleClient, impl Service<RoleClient>>, Trace)> {
    let mut server = Server::new(tools);
    server.register(store.extension())?;
    let mut client = Client::new(());
    if let Some(ext) = extension {
        client.register(ext)?;
    }
    let trace = Trace::default();
    let (a, to_server) = duplex(8192);
    let (b, to_client) = duplex(8192);
    let (from_server, to_server) = split(to_server);
    let (from_client, to_client) = split(to_client);
    tokio::spawn(relay(from_client, to_server, trace.clone(), |_| {}));
    tokio::spawn(relay(from_server, to_client, trace.clone(), edit));
    let server = server.build()?;
    tokio::spawn(async move {
        server.serve(a).await.unwrap().waiting().await.unwrap();
    });
    let client = client
        .build()?
        .serve_with_lifecycle(
            client_transport(b),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;
    Ok((client, trace))
}

pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}
