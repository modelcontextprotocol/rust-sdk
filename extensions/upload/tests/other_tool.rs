//! A separate tool author supplies ordinary rmcp parameters and handlers.
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use mcp_example_upload::{
    Storage, UploadedFile, call_with_file, client_extension, client_transport,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ServiceExt,
    extension::{Client, Server},
    handler::server::wrapper::Parameters,
    model::{CallToolRequestParams, CallToolResult, JsonObject, ProtocolVersion},
    schemars, tool, tool_router,
};
use serde_json::json;

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Search {
    document: UploadedFile,
    needle: u8,
}

#[derive(Default, Clone)]
struct Tools {
    observed: Arc<Mutex<Option<PathBuf>>>,
}

#[tool_router(server_handler)]
impl Tools {
    #[tool]
    async fn count_matches(
        &self,
        Parameters(input): Parameters<Search>,
    ) -> Result<CallToolResult, String> {
        let path = input.document.as_path();
        *self.observed.lock().unwrap() = Some(path.to_owned());
        let bytes = tokio::fs::read(path).await.unwrap();
        let count = bytes.iter().filter(|&&b| b == input.needle).count();
        if count == 0 {
            return Err("No matches".into());
        }
        Ok(CallToolResult::structured(json!({"count": count})))
    }

    #[tool]
    fn ping(&self) -> CallToolResult {
        CallToolResult::structured(json!({"ok": true}))
    }
}

#[tokio::test]
async fn only_file_tools_get_a_temporary_path() -> Result<(), Box<dyn std::error::Error>> {
    let store = Storage::bind().await?;
    let tools = Tools::default();
    let mut server = Server::new(tools.clone());
    server.register(store.extension(Tools::tool_router().list_all())?)?;
    let mut client = Client::new(());
    client.register(client_extension(store.address))?;
    let (a, b) = tokio::io::duplex(8192);
    let task = tokio::spawn(server.build()?.serve(a));
    let client = client
        .build()?
        .serve_with_lifecycle(
            client_transport(b),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    let search = |args| CallToolRequestParams::new("count_matches").with_arguments(args);
    let forged = JsonObject::from_iter([
        ("document".into(), json!("/client/supplied/path")),
        ("needle".into(), json!(7)),
    ]);
    assert_eq!(client.call_tool(search(forged)).await?.is_error, Some(true));
    assert!(tools.observed.lock().unwrap().is_none());

    for (size, needle, count) in [(2048, 7, 2048), (4, 8, 1), (2048, 9, 0)] {
        let params = search(JsonObject::from_iter([("needle".into(), json!(needle))]));
        let mut bytes = vec![7; size];
        bytes.push(8);
        let reply = call_with_file(&client, params, "document", "sample.bin", bytes.into()).await?;
        let path = tools.observed.lock().unwrap().take().unwrap();
        assert!(!path.try_exists()?);
        assert_eq!(reply.is_error == Some(true), count == 0);
        if count > 0 {
            assert_eq!(reply.structured_content.unwrap()["count"], count);
        }
    }
    let ping = client.call_tool(CallToolRequestParams::new("ping")).await?;
    assert_eq!(ping.structured_content, Some(json!({"ok": true})));
    let server = task.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
