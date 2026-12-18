mod common;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use common::{Result, connect_to, http_client};
use mcp_example_files::{
    DownloadableFile, ID, MAX_SIZE, Storage, UploadedFile, call_with_file, client_extension,
    download_only, receive_file,
};
use rmcp::{
    ErrorData, ServiceError,
    extension::Extension,
    handler::server::wrapper::Parameters,
    model::{CallToolRequestParams, ErrorCode, JsonObject},
    schemars, tool, tool_router,
};
use serde_json::{Value, json};
const REPORT: &[u8] = b"id,amount\n1,2\n";

#[derive(Clone, Default)]
struct Exports(Arc<AtomicUsize>);

#[tool_router(server_handler)]
impl Exports {
    #[tool(meta = download_only())]
    async fn export(&self) -> Result<DownloadableFile, ErrorData> {
        self.0.fetch_add(1, Ordering::Relaxed);
        DownloadableFile::new("report.csv", "text/csv", Bytes::from_static(REPORT))
    }
}

#[tokio::test]
async fn download_only_tools_require_download_before_dispatch() -> Result {
    let store = Storage::bind().await?;
    let exports = Exports::default();
    let upload = JsonObject::from_iter([("upload".into(), json!({}))]);
    for extension in [None, Some(Extension::new(ID, upload))] {
        let (client, _) = connect_to(exports.clone(), &store, extension, |_| {}).await?;
        assert!(client.list_tools(None).await?.tools.is_empty());
        let Err(ServiceError::McpError(err)) =
            client.call_tool(CallToolRequestParams::new("export")).await
        else {
            panic!("expected missing download capability")
        };
        assert_eq!(err.code, ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(
            err.data.unwrap()["requiredCapabilities"]["extensions"][ID]["download"],
            json!({})
        );
    }
    assert_eq!(exports.0.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn only_approved_downloads_consume_a_target_and_create_a_local_file() -> Result {
    let store = Storage::bind().await?;
    let (client, trace) = connect_to(
        Exports::default(),
        &store,
        Some(client_extension(store.address)),
        |r| {
            r["_meta"]["example.org/other"] = json!(42);
        },
    )
    .await?;
    let list = client.list_tools(None).await?;
    assert_eq!(list.tools[0].name, "export");
    assert!(!serde_json::to_string(&list)?.contains("example.org/download-only"));

    for approved in [false, true] {
        let call = client.call_tool(CallToolRequestParams::new("export"));
        let (result, file) = if approved {
            receive_file(call).await?
        } else {
            (call.await?, None)
        };
        let wire = trace
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["result"]["_meta"][ID]["downloads"].is_array())
            .unwrap()["result"]
            .clone();
        let target = &wire["_meta"][ID]["downloads"][0];
        assert_eq!(target["name"], "report.csv");
        assert_eq!(target["mimeType"], "text/csv");
        assert_eq!(target["size"], REPORT.len());
        assert_eq!(target["digest"]["algorithm"], "sha-256");
        assert_eq!(target["credentials"], "omit");
        let url = target["url"].as_str().unwrap();
        assert!(url.starts_with(&format!("http://{}/downloads/", store.address)));
        assert!(!result.content.is_empty());
        assert_eq!(json!(result.content), wire["content"]);
        assert_eq!(json!(result.meta), json!({"example.org/other": 42}));
        assert!(!serde_json::to_string(&result)?.contains(url));

        // A GET consumes the target. A skipped download should still be available.
        let response = http_client()?.get(url).send().await?;
        if approved {
            assert_eq!(response.status(), 404);
            let file = file.expect("downloaded file");
            let path = file.as_path().to_owned();
            assert_eq!(tokio::fs::read(&path).await?, REPORT);
            drop(file);
            assert!(!path.exists());
        } else {
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(response.bytes().await?, REPORT);
        }
    }
    Ok(())
}

#[tokio::test]
async fn corrupt_downloads_fail_without_repeating_the_tool() -> Result {
    let faults: [fn(&mut Value); 3] = [
        |r| r["_meta"][ID]["downloads"][0]["digest"]["value"] = json!("A".repeat(43)),
        |r| r["_meta"][ID]["downloads"][0]["size"] = json!(REPORT.len() - 1),
        |r| r["_meta"][ID]["downloads"][0]["size"] = json!(REPORT.len() + 1),
    ];
    for fault in faults {
        let store = Storage::bind().await?;
        let exports = Exports::default();
        let (client, _) = connect_to(
            exports.clone(),
            &store,
            Some(client_extension(store.address)),
            fault,
        )
        .await?;
        let call = client.call_tool(CallToolRequestParams::new("export"));
        assert!(receive_file(call).await.is_err());
        assert_eq!(exports.0.load(Ordering::Relaxed), 1);
        assert_eq!(client.list_tools(None).await?.tools[0].name, "export");
    }
    Ok(())
}

#[tokio::test]
async fn a_download_without_content_cannot_expose_a_target() -> Result {
    let faults: [fn(&mut Value); 3] = [
        |r| *r = json!({"_meta":r["_meta"]}),
        |r| *r = json!({"_meta":r["_meta"], "resultType":"complete"}),
        |r| r["content"] = json!([]),
    ];
    for fault in faults {
        let store = Storage::bind().await?;
        let (client, _) = connect_to(
            Exports::default(),
            &store,
            Some(client_extension(store.address)),
            fault,
        )
        .await?;
        let call = client.call_tool(CallToolRequestParams::new("export"));
        assert!(matches!(call.await, Err(ServiceError::UnexpectedResponse)));
    }
    Ok(())
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct Input {
    file: UploadedFile,
}

struct Copier;

#[tool_router(server_handler)]
impl Copier {
    #[tool(meta = download_only())]
    async fn copy_file(
        &self,
        Parameters(input): Parameters<Input>,
    ) -> Result<DownloadableFile, ErrorData> {
        DownloadableFile::from_path(input.file.as_path()).await
    }
}

#[tokio::test]
async fn concurrent_uploads_and_downloads_keep_their_own_bytes() -> Result {
    let store = Storage::bind().await?;
    let (client, _) = connect_to(
        Copier,
        &store,
        Some(client_extension(store.address)),
        |_| {},
    )
    .await?;
    let copy = |size, byte| {
        let client = &client;
        async move {
            let bytes = Bytes::from(vec![byte; size]);
            let call = call_with_file(
                client,
                CallToolRequestParams::new("copy_file"),
                "file",
                "same.bin",
                bytes.clone(),
            );
            let (result, file) = receive_file(call).await?;
            assert!(result.meta.is_none());
            let file = file.expect("verified file");
            assert_eq!(tokio::fs::read(file.as_path()).await?, bytes);
            Ok::<_, Box<dyn std::error::Error>>(file)
        }
    };
    let (empty, small, large) =
        tokio::try_join!(copy(0, 0), copy(1025, 1), copy(MAX_SIZE as usize, 2))?;
    assert_ne!(empty.as_path(), small.as_path());
    assert_ne!(small.as_path(), large.as_path());
    Ok(())
}
