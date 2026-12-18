use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use bytes::Bytes;
use mcp_example_upload::{
    ID, MAX_INLINE, MAX_SIZE, Storage, call_with_file, client_extension, client_transport,
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, RoleClient, RoleServer, ServerHandler,
    Service, ServiceError, ServiceExt,
    extension::{Client, Extension, Server},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, JsonObject,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerConfig, Tool,
    },
    service::{RequestContext, RunningService},
};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf, duplex, split,
};

#[path = "../src/tools.rs"]
mod tools;
use tools::Tools;

const TOOL: &str = "fingerprint";

async fn fingerprint<S: Service<RoleClient>>(
    client: &RunningService<RoleClient, S>,
    name: &str,
    bytes: Bytes,
) -> std::result::Result<CallToolResult, ServiceError> {
    call_with_file(
        client,
        CallToolRequestParams::new(TOOL),
        "file",
        name,
        bytes,
    )
    .await
}

type Trace = Arc<Mutex<Vec<Value>>>;
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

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

async fn connect(
    store: &Storage,
    extension: Option<Extension<RoleClient>>,
    edit: fn(&mut Value),
) -> Result<(RunningService<RoleClient, impl Service<RoleClient>>, Trace)> {
    connect_to(Tools, store, extension, edit).await
}

async fn connect_to(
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

#[tokio::test]
async fn two_mib_travels_by_http_then_rmcp_retries_once() -> Result {
    let store = Storage::bind().await?;
    let (client, trace) = connect(&store, Some(client_extension(store.address)), |_| {}).await?;
    let bytes = Bytes::from(vec![42; 2 * 1024 * 1024]);
    let result = fingerprint(&client, "sample.bin", bytes).await?;
    assert_eq!(
        result.structured_content,
        Some(json!({
            "size": 2097152, "sha256": "UtQ0y8O3b6XORID-_jx3aba-JwhDTtPqc1wxsSE8HTg"
        }))
    );
    let trace = trace.lock().unwrap();
    let calls = trace
        .iter()
        .filter(|m| m["method"] == "tools/call")
        .collect::<Vec<_>>();
    let [first, retry] = calls.as_slice() else {
        panic!("expected exactly two rounds")
    };
    let list = trace.iter().find(|m| m["method"] == "tools/list").unwrap();
    for request in [list, *first, *retry] {
        assert_eq!(
            request["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
                [ID]["upload"],
            json!({})
        );
    }
    let args = &first["params"]["arguments"];
    assert_eq!(first["params"]["name"], TOOL);
    assert!(args["file"].get("data").is_none());
    assert!(first["params"].get("requestState").is_none());
    let response = trace
        .iter()
        .find(|m| m["id"] == first["id"] && m.get("result").is_some())
        .unwrap();
    let challenge = &response["result"];
    assert_eq!(challenge["resultType"], "input_required");
    assert!(challenge.get("inputRequests").is_none());
    let target = &challenge["_meta"][ID]["uploads"][0];
    assert_eq!(target["fileId"], args["file"]["id"]);
    assert_eq!(target["credentials"], "omit");
    assert!(
        target["url"]
            .as_str()
            .unwrap()
            .starts_with(&format!("http://{}/uploads/", store.address))
    );
    assert_ne!(retry["id"], first["id"]);
    assert_eq!(retry["params"]["name"], TOOL);
    assert_eq!(&retry["params"]["arguments"], args);
    assert!(challenge["requestState"].is_string());
    assert_eq!(retry["params"]["requestState"], challenge["requestState"]);
    assert!(retry["params"].get("inputResponses").is_none());
    Ok(())
}

#[tokio::test]
async fn empty_inline_and_concurrent_uploads_are_isolated() -> Result {
    let store = Storage::bind().await?;
    let (client, trace) = connect(&store, Some(client_extension(store.address)), |_| {}).await?;
    for size in [0, MAX_INLINE] {
        let result = fingerprint(&client, "file", Bytes::from(vec![42; size as usize])).await?;
        assert_eq!(result.structured_content.unwrap()["size"], size);
        let frames = trace.lock().unwrap();
        let call = frames
            .iter()
            .rev()
            .find(|m| m["method"] == "tools/call")
            .unwrap();
        assert_eq!(
            call["params"]["arguments"]["file"].get("data").is_some(),
            size > 0
        );
        assert!(
            !frames
                .iter()
                .any(|m| m["result"]["resultType"] == "input_required")
        );
    }
    let (a, b) = tokio::join!(
        fingerprint(
            &client,
            "same",
            Bytes::from(vec![1; MAX_INLINE as usize + 1])
        ),
        fingerprint(&client, "same", Bytes::from(vec![2; MAX_SIZE as usize])),
    );
    assert_eq!(a?.structured_content.unwrap()["size"], MAX_INLINE + 1);
    assert_eq!(b?.structured_content.unwrap()["size"], MAX_SIZE);
    assert!(
        fingerprint(
            &client,
            "large",
            Bytes::from(vec![3; MAX_SIZE as usize + 1])
        )
        .await
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn rejected_challenges_and_failed_http_never_retry() -> Result {
    let faults: [fn(&mut Value); 6] = [
        |r| r["inputRequests"] = Value::Null,
        |r| r["inputRequests"] = json!({}),
        |r| r["requestState"] = Value::Null,
        |r| r["_meta"][ID]["uploads"][0]["fileId"] = json!("unknown"),
        |r| {
            let targets = r["_meta"][ID]["uploads"].as_array_mut().unwrap();
            targets.push(targets[0].clone());
        },
        // A valid target at the approved origin, but the token is unknown (HTTP 404).
        |r| {
            let url = &mut r["_meta"][ID]["uploads"][0]["url"];
            let prefix = url.as_str().unwrap().rsplit_once('/').unwrap().0;
            *url = json!(format!("{prefix}/{}", uuid::Uuid::new_v4()));
        },
    ];
    for fault in faults {
        let store = Storage::bind().await?;
        let (client, trace) = connect(&store, Some(client_extension(store.address)), fault).await?;
        let bytes = Bytes::from(vec![1; MAX_INLINE as usize + 1]);
        assert!(fingerprint(&client, "test", bytes).await.is_err());
        // A bad upload challenge must not tear down unrelated calls.
        assert_eq!(client.list_tools(None).await?.tools[0].name, TOOL);
        assert_eq!(
            trace
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m["method"] == "tools/call")
                .count(),
            1
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_second_upload_challenge_fails_the_logical_call() -> Result {
    let store = Storage::bind().await?;
    // Replace the final tool response with another challenge. The approval
    // has already been used. Reject it before looking at the new targets.
    let (client, trace) = connect(&store, Some(client_extension(store.address)), |r| {
        if r.get("structuredContent").is_some() {
            *r = json!({"resultType":"input_required", "requestState":"again",
                "_meta":{(ID):{"uploads":[]}}});
        }
    })
    .await?;
    let bytes = Bytes::from(vec![1; MAX_INLINE as usize + 1]);
    assert!(matches!(
        fingerprint(&client, "test", bytes).await,
        Err(ServiceError::UnexpectedResponse)
    ));
    assert_eq!(
        trace
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "tools/call")
            .count(),
        2
    );
    Ok(())
}

fn call(file: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(TOOL).with_arguments(JsonObject::from_iter([("file".into(), file)]))
}

#[tokio::test]
async fn undeclared_client_can_inline_but_cannot_obtain_targets() -> Result {
    let store = Storage::bind().await?;
    let (client, _) = connect(&store, None, |_| {}).await?;
    assert!(client.list_tools(None).await?.tools.is_empty());
    let mut file = json!({"id":"f","mimeType":"text/plain","size":3});
    let Err(ServiceError::McpError(err)) = client.call_tool_once(call(file.clone())).await else {
        panic!("expected missing capability")
    };
    assert_eq!(err.code, ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY);
    assert_eq!(
        err.data.unwrap()["requiredCapabilities"]["extensions"][ID]["upload"],
        json!({})
    );
    for invalid in [Value::Null, json!("AA=="), json!("!")] {
        file["data"] = invalid;
        assert_eq!(
            client.call_tool(call(file.clone())).await?.is_error,
            Some(true)
        );
    }
    let empty = call(json!({"id":"e","mimeType":"text/plain","size":0,"data":""}));
    assert_ne!(client.call_tool(empty).await?.is_error, Some(true));
    file["data"] = json!("YWJj");
    assert_eq!(
        client
            .call_tool(call(file))
            .await?
            .structured_content
            .unwrap()["size"],
        3
    );
    Ok(())
}

// Pause after a real PUT so the test controls when to send the retry.
async fn upload(
    client: &RunningService<RoleClient, impl Service<RoleClient>>,
    store: &Storage,
    params: CallToolRequestParams,
    body: &'static str,
) -> Result<CallToolRequestParams> {
    let CallToolResponse::InputRequired(input) = client.call_tool_once(params.clone()).await?
    else {
        panic!("expected target")
    };
    let meta = input.meta.unwrap();
    let url = meta[ID]["uploads"][0]["url"].as_str().unwrap();
    assert!(url.starts_with(&format!("http://{}/uploads/", store.address)));
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    assert_eq!(http.put(url).body(body).send().await?.status(), 204);
    Ok(params.with_request_state(input.request_state.unwrap()))
}

#[derive(Default)]
struct DynamicTools {
    tool: Mutex<Option<Tool>>,
    calls: AtomicUsize,
}

impl ServerHandler for DynamicTools {
    fn get_info(&self) -> ServerConfig {
        ServerHandler::get_info(&Tools)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tool
            .lock()
            .unwrap()
            .as_ref()
            .filter(|t| t.name == name)
            .cloned()
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            self.get_tool(TOOL).into_iter().collect(),
        ))
    }

    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Tools.call_tool(params, ctx).await
    }
}

#[tokio::test]
async fn listing_filters_the_current_definition_for_an_undeclared_client() -> Result {
    let store = Storage::bind().await?;
    let tools = Arc::new(DynamicTools::default());
    let (client, _) = connect_to(tools.clone(), &store, None, |_| {}).await?;
    let ordinary = Tool::new(TOOL, "Ordinary tool", JsonObject::new());
    *tools.tool.lock().unwrap() = Some(ordinary.clone());
    assert_eq!(client.list_tools(None).await?.tools, vec![ordinary]);
    *tools.tool.lock().unwrap() = Tools.get_tool(TOOL);
    assert!(client.list_tools(None).await?.tools.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_changed_or_removed_tool_invalidates_the_pending_upload() -> Result {
    let store = Storage::bind().await?;
    let tools = Arc::new(DynamicTools::default());
    let caps = JsonObject::from_iter([("upload".into(), json!({}))]);
    let (client, trace) = connect_to(
        tools.clone(),
        &store,
        Some(Extension::new(ID, caps)),
        |_| {},
    )
    .await?;

    // Add the tool after registration and call it without listing first.
    let original = Tools.get_tool(TOOL).unwrap();
    *tools.tool.lock().unwrap() = Some(original.clone());
    let params = call(json!({"id":"f","mimeType":"text/plain","size":3}));
    let mut changed = original.clone();
    // The file field stays identical. Only another parameter changes.
    Arc::make_mut(&mut changed.input_schema)["properties"]["label"] = json!({"type":"string"});
    let mut ordinary = original.clone();
    Arc::make_mut(&mut ordinary.input_schema)["properties"]["file"]
        .as_object_mut()
        .unwrap()
        .remove("x-mcp-file")
        .unwrap();

    let mut renamed = original.clone();
    renamed.title = Some("A new title".into());

    for replacement in [Some(changed), Some(ordinary), Some(renamed), None] {
        let retry = upload(&client, &store, params.clone(), "abc").await?;
        // Restoring the original definition must not revive rejected state.
        for definition in [replacement, Some(original.clone())] {
            *tools.tool.lock().unwrap() = definition;
            assert!(matches!(client.call_tool_once(retry.clone()).await,
                Err(ServiceError::McpError(e)) if e.code == ErrorCode::INVALID_PARAMS));
            assert_eq!(tools.calls.load(Ordering::Relaxed), 0);
        }
    }
    let retry = upload(&client, &store, params, "abc").await?;
    let reply = client.call_tool(retry).await?;
    assert_eq!(reply.structured_content.unwrap()["size"], 3);
    assert_eq!(tools.calls.load(Ordering::Relaxed), 1);
    assert!(
        trace
            .lock()
            .unwrap()
            .iter()
            .all(|m| m["method"] != "tools/list")
    );
    Ok(())
}

#[tokio::test]
async fn same_length_corruption_is_a_tool_error() -> Result {
    let store = Storage::bind().await?;
    let caps = JsonObject::from_iter([("upload".into(), json!({}))]);
    let (client, _) = connect(&store, Some(Extension::new(ID, caps)), |_| {}).await?;
    // The declared digest is for "abc". The target receives "abd".
    let params = call(json!({"id":"f","mimeType":"text/plain","size":3,
        "digest":{"algorithm":"sha-256","value":"ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"}
    }));
    let retry = upload(&client, &store, params, "abd").await?;
    let reply = client.call_tool(retry).await?;
    assert_eq!(reply.is_error, Some(true));
    assert!(reply.structured_content.unwrap().get("sha256").is_none());
    Ok(())
}

#[tokio::test]
async fn state_cannot_substitute_for_bytes_or_be_reused() -> Result {
    let store = Storage::bind().await?;
    // Drive the individual rounds manually to test a misbehaving caller.
    let caps = JsonObject::from_iter([("upload".into(), json!({}))]);
    let (client, _) = connect(&store, Some(Extension::new(ID, caps)), |_| {}).await?;
    let mut file = json!({"id":"f","mimeType":"text/plain","size":3});
    let CallToolResponse::InputRequired(input) = client.call_tool_once(call(file.clone())).await?
    else {
        panic!("expected target")
    };
    let state = input.request_state.unwrap();
    let url = input.meta.unwrap()[ID]["uploads"][0]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(url.starts_with(&format!("http://{}/uploads/", store.address)));
    let retry = |f| call(f).with_request_state(&state);
    assert_eq!(
        client.call_tool(retry(file.clone())).await?.is_error,
        Some(true)
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    assert_eq!(http.put(&url).body("ab").send().await?.status(), 400);
    assert_eq!(http.put(&url).body("abc").send().await?.status(), 204);
    assert_eq!(http.put(&url).body("abc").send().await?.status(), 409);
    let mut changed = file.clone();
    changed["id"] = json!("other");
    assert!(
        matches!(client.call_tool(retry(changed)).await, Err(ServiceError::McpError(e)) if e.code == ErrorCode::INVALID_PARAMS)
    );
    let mut with_extra = retry(file.clone());
    with_extra
        .arguments
        .as_mut()
        .unwrap()
        .insert("extra".into(), json!(true));
    let switched_tool = CallToolRequestParams::new("other").with_request_state(&state);
    for request in [with_extra, switched_tool] {
        assert!(
            matches!(client.call_tool(request).await, Err(ServiceError::McpError(e)) if e.code == ErrorCode::INVALID_PARAMS)
        );
    }
    file["size"] = json!(3.0);
    assert_eq!(
        client
            .call_tool(retry(file.clone()))
            .await?
            .structured_content
            .unwrap()["size"],
        3
    );
    assert!(
        matches!(client.call_tool(retry(file)).await, Err(ServiceError::McpError(e)) if e.code == ErrorCode::INVALID_PARAMS)
    );
    assert_eq!(http.put(&url).body("abc").send().await?.status(), 404);
    Ok(())
}
