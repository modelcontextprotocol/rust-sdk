//! An application can elicit input before Files handles the same logical call.
#[path = "../examples/files/handler.rs"]
mod handler;

use std::sync::{Arc, Mutex};

use handler::{REPORT, Tools};
use mcp_example_files::{Storage, call_with_file, client_extension, receive_file};
use rmcp::{
    ClientHandler, ClientLifecycleMode, ClientServiceExt, ErrorData, RoleClient, RoleServer,
    ServiceExt,
    extension::{Client, Middleware, MiddlewareFuture, Next, ReceiveContext, Server},
    model::{
        CallToolRequestParams, ClientCapabilities, ClientConfig, ClientRequest,
        ElicitRequestParams, ElicitResult, ElicitationAction, Implementation, InputRequiredResult,
        ProtocolVersion, ServerResult,
    },
    service::RequestContext,
};
use serde_json::json;

// This test application consumes its own answer before passing the call to Files.
#[derive(Clone, Default)]
struct AskFirst(Arc<Mutex<Vec<CallToolRequestParams>>>);

impl Middleware<RoleServer> for AskFirst {
    fn receive<'a>(
        &'a self,
        mut request: ClientRequest,
        _: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        if let ClientRequest::CallToolRequest(call) = &mut request {
            let params = &mut call.params;
            self.0.lock().unwrap().push(params.clone());
            if params.request_state.as_deref() == Some("prompt") {
                let answers = params.input_responses.take().unwrap();
                assert_eq!(answers["confirm"]["action"], "accept");
                params.request_state = None;
            } else if params.request_state.is_none() {
                let inputs = serde_json::from_value(json!({
                    "confirm": {
                        "method": "elicitation/create",
                        "params": {
                            "mode": "form",
                            "message": "Continue?",
                            "requestedSchema": {"type": "object", "properties": {}}
                        }
                    }
                }))
                .unwrap();
                let prompt = InputRequiredResult::new(Some(inputs), Some("prompt".into()));
                return Box::pin(async { Ok(ServerResult::InputRequiredResult(prompt)) });
            }
        }
        next.run(request)
    }
}

struct Accept;

impl ClientHandler for Accept {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::builder().enable_elicitation().build(),
            Implementation::new("test-client", "1"),
        )
    }

    async fn create_elicitation(
        &self,
        _: ElicitRequestParams,
        _: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        Ok(ElicitResult::new(ElicitationAction::Accept).with_content(json!({})))
    }
}

#[tokio::test]
async fn elicitation_can_precede_either_transfer() -> Result<(), Box<dyn std::error::Error>> {
    let store = Storage::bind().await?;
    let ask = AskFirst::default();
    let mut server = Server::new(Tools);
    server.layer(ask.clone());
    server.register(store.extension())?;
    let mut client = Client::new(Accept);
    client.register(client_extension(store.address))?;
    let (a, b) = tokio::io::duplex(8192);
    let task = tokio::spawn(server.build()?.serve(a));
    let client = client
        .build()?
        .serve_with_lifecycle(
            b,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    let request = CallToolRequestParams::new("export_report");
    let (_, report) = receive_file(client.call_tool(request)).await?;
    assert_eq!(tokio::fs::read(report.unwrap().as_path()).await?, REPORT);

    let request = CallToolRequestParams::new("fingerprint");
    let result = call_with_file(
        &client,
        request,
        "file",
        "sample.bin",
        vec![42; 1025].into(),
    )
    .await?;
    assert_eq!(result.structured_content.unwrap()["size"], 1025);

    client.cancel().await?;
    task.await??.cancel().await?;
    let calls = ask.0.lock().unwrap();
    let [export, export_answer, first, answer, uploaded] = calls.as_slice() else {
        panic!("expected two calls for download and three for upload");
    };
    assert_eq!(export.name, "export_report");
    assert!(export_answer.input_responses.is_some());
    assert_eq!(first.name, "fingerprint");
    assert_eq!(first.arguments, answer.arguments);
    assert_eq!(answer.arguments, uploaded.arguments);
    assert!(answer.input_responses.is_some());
    assert!(uploaded.input_responses.is_none());
    assert!(uploaded.request_state.is_some());
    assert_ne!(answer.request_state, uploaded.request_state);
    Ok(())
}
