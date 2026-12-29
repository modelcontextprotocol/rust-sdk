//! Behavior and edge-case coverage for SEP-2322 multi round-trip requests (MRTR).
//!
//! These tests drive a real client/server pair over an in-memory duplex stream
//! and exercise the auto fulfill/retry loop, the manual `*_once` escape hatch,
//! and the server-side version gating.

// Sampling/Roots are SEP-2577-deprecated but still used to model MRTR input requests.
#![allow(deprecated)]
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use rmcp::{
    ClientHandler, ServerHandler,
    handler::server::{
        prompt::InputResponses as PromptInputResponses,
        router::{Router, prompt::PromptRoute},
        tool::{InputResponses as ToolInputResponses, RequestState},
        wrapper::Parameters,
    },
    model::*,
    prompt, prompt_handler, prompt_router,
    service::{
        PeerRequestOptions, RequestContext, RoleClient, RoleServer, Service, ServiceError,
        serve_directly,
    },
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

/// A `requestState` value with characters that must survive a byte-exact echo:
/// dots (the codec delimiter), base64 punctuation, whitespace, and quotes.
const TRICKY_STATE: &str = "st.ate/with+special=chars and spaces \"quotes\"\n\ttab";

// =============================================================================
// Test handlers
// =============================================================================

/// A stateless MRTR server whose behavior is selected by the tool/prompt/resource
/// name. Round progression is derived entirely from `request_state` and
/// `input_responses`, as required by the stateless MRTR pattern.
#[derive(Clone, Default)]
struct MrtrServer {
    calls: Arc<AtomicUsize>,
}

fn elicitation_request(message: &str) -> InputRequest {
    InputRequest::Elicitation(ElicitRequest::new(
        ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: message.into(),
            requested_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }))
            .unwrap(),
        },
    ))
}

fn url_elicitation_request() -> InputRequest {
    InputRequest::Elicitation(ElicitRequest::new(
        ElicitRequestParams::UrlElicitationParams {
            meta: None,
            message: "Sign in".into(),
            url: "https://example.com/login".into(),
            elicitation_id: String::new(),
        },
    ))
}

fn sampling_request() -> InputRequest {
    InputRequest::CreateMessage(CreateMessageRequest::new(CreateMessageRequestParams::new(
        vec![SamplingMessage::user_text("What is the capital of France?")],
        100,
    )))
}

fn roots_request() -> InputRequest {
    InputRequest::ListRoots(ListRootsRequest::default())
}

fn single_elicitation(state: &str) -> InputRequiredResult {
    let mut requests = InputRequests::new();
    requests.insert("answer".to_string(), elicitation_request("Name?"));
    InputRequiredResult::new(Some(requests), Some(state.into()))
}

#[derive(Clone)]
struct MacroMrtrServer;

#[derive(Deserialize, JsonSchema)]
struct MacroMrtrArguments {
    greeting: String,
}

#[tool_router]
impl MacroMrtrServer {
    #[tool(description = "Greet a user after collecting their name")]
    async fn greet(
        &self,
        Parameters(arguments): Parameters<MacroMrtrArguments>,
        RequestState(request_state): RequestState,
        ToolInputResponses(input_responses): ToolInputResponses,
    ) -> Result<CallToolResponse, ErrorData> {
        match request_state.as_deref() {
            None => Ok(single_elicitation("macro-state").into()),
            Some("macro-state") => {
                let name = input_responses
                    .as_ref()
                    .and_then(|responses| responses.get("answer"))
                    .and_then(|response| response["content"]["name"].as_str())
                    .ok_or_else(|| ErrorData::invalid_params("missing name response", None))?;
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "{}, {name}",
                    arguments.greeting
                ))])
                .into())
            }
            Some(other) => Err(ErrorData::invalid_params(
                format!("unexpected request state {other:?}"),
                None,
            )),
        }
    }
}

#[tool_handler]
impl ServerHandler for MacroMrtrServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info
    }
}

#[derive(Clone)]
struct MacroMrtrPromptServer;

#[prompt_router]
impl MacroMrtrPromptServer {
    #[prompt(description = "Greet a user after collecting their name")]
    async fn greet(
        &self,
        Parameters(arguments): Parameters<MacroMrtrArguments>,
        RequestState(request_state): RequestState,
        PromptInputResponses(input_responses): PromptInputResponses,
    ) -> Result<GetPromptResponse, ErrorData> {
        match request_state.as_deref() {
            None => Ok(single_elicitation("macro-prompt-state").into()),
            Some("macro-prompt-state") => {
                let name = input_responses
                    .as_ref()
                    .and_then(|responses| responses.get("answer"))
                    .and_then(|response| response["content"]["name"].as_str())
                    .ok_or_else(|| ErrorData::invalid_params("missing name response", None))?;
                Ok(GetPromptResult::new(vec![PromptMessage::new_text(
                    Role::Assistant,
                    format!("{}, {name}", arguments.greeting),
                )])
                .into())
            }
            Some(other) => Err(ErrorData::invalid_params(
                format!("unexpected request state {other:?}"),
                None,
            )),
        }
    }
}

#[prompt_handler]
impl ServerHandler for MacroMrtrPromptServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_prompts().build());
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info
    }
}

/// A prompt route for `Router` that reads the MRTR retry fields straight from
/// its `PromptContext`.
fn routed_mrtr_prompt() -> PromptRoute<MrtrServer> {
    PromptRoute::new_dyn(
        Prompt::new(
            "routed",
            Some("Greet a user after collecting their name"),
            None,
        ),
        |context| {
            Box::pin(async move {
                match context.request_state.as_deref() {
                    None => Ok(single_elicitation("router-prompt-state").into()),
                    Some("router-prompt-state") => {
                        let name = context
                            .input_responses
                            .as_ref()
                            .and_then(|responses| responses.get("answer"))
                            .and_then(|response| response["content"]["name"].as_str())
                            .ok_or_else(|| {
                                ErrorData::invalid_params("missing name response", None)
                            })?;
                        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
                            Role::Assistant,
                            format!("hello, {name}"),
                        )])
                        .into())
                    }
                    Some(other) => Err(ErrorData::invalid_params(
                        format!("unexpected request state {other:?}"),
                        None,
                    )),
                }
            })
        },
    )
}

impl MrtrServer {
    fn call_tool_impl(
        &self,
        request: CallToolRequestParams,
    ) -> Result<CallToolResponse, ErrorData> {
        let responses = request.input_responses.as_ref();
        let state = request.request_state.as_deref();
        match request.name.as_ref() {
            // Single round: one elicitation, then complete.
            "single" => match responses {
                None => Ok(single_elicitation("state-single").into()),
                Some(map) => {
                    if state != Some("state-single") {
                        return Err(ErrorData::internal_error("request_state not echoed", None));
                    }
                    let answer = map
                        .get("answer")
                        .ok_or_else(|| ErrorData::internal_error("missing answer", None))?;
                    if answer["action"] != "accept" || answer["content"]["name"] != "Ferris" {
                        return Err(ErrorData::internal_error("unexpected elicit result", None));
                    }
                    Ok(CallToolResult::success(vec![ContentBlock::text("done")]).into())
                }
            },
            // Two elicitation rounds before completing.
            "multi_round" => match state {
                None => Ok(single_elicitation("round-1").into()),
                Some("round-1") => Ok(single_elicitation("round-2").into()),
                Some("round-2") => {
                    Ok(CallToolResult::success(vec![ContentBlock::text("multi-done")]).into())
                }
                Some(other) => Err(ErrorData::internal_error(
                    format!("unexpected round state {other:?}"),
                    None,
                )),
            },
            // Several input requests fulfilled concurrently in a single round.
            "multi_request" => match responses {
                None => {
                    let mut requests = InputRequests::new();
                    requests.insert("form".to_string(), elicitation_request("Name?"));
                    requests.insert("sample".to_string(), sampling_request());
                    requests.insert("roots".to_string(), roots_request());
                    Ok(InputRequiredResult::new(Some(requests), Some("multi-req".into())).into())
                }
                Some(map) => {
                    for key in ["form", "sample", "roots"] {
                        if !map.contains_key(key) {
                            return Err(ErrorData::internal_error(
                                format!("missing response for {key}"),
                                None,
                            ));
                        }
                    }
                    Ok(CallToolResult::success(vec![ContentBlock::text("multi-req-done")]).into())
                }
            },
            // State-only load shedding: two state-only rounds, then complete.
            "state_only" => match state {
                None => Ok(InputRequiredResult::from_request_state("so-1").into()),
                Some("so-1") => Ok(InputRequiredResult::from_request_state("so-2").into()),
                Some("so-2") => {
                    Ok(CallToolResult::success(vec![ContentBlock::text("state-done")]).into())
                }
                Some(other) => Err(ErrorData::internal_error(
                    format!("unexpected state {other:?}"),
                    None,
                )),
            },
            // Never completes: used to exercise the max-rounds cap.
            "loops" => Ok(single_elicitation("loop").into()),
            "malformed" => Ok(InputRequiredResult::new(None, None).into()),
            // Triggers a failure inside the client's elicitation handler.
            "handler_error" => {
                let mut requests = InputRequests::new();
                requests.insert("answer".to_string(), elicitation_request("FAIL"));
                Ok(InputRequiredResult::new(Some(requests), Some("state".into())).into())
            }
            // URL-mode elicitation, which `MrtrClient` does not declare.
            "url_elicitation" => match responses {
                None => {
                    let mut requests = InputRequests::new();
                    requests.insert("answer".to_string(), url_elicitation_request());
                    Ok(InputRequiredResult::new(Some(requests), Some("url".into())).into())
                }
                Some(_) => Ok(CallToolResult::success(vec![ContentBlock::text("url-done")]).into()),
            },
            // Tool-enabled sampling, which `MrtrClient` does not declare.
            "tool_sampling" => match responses {
                None => {
                    let InputRequest::CreateMessage(mut request) = sampling_request() else {
                        unreachable!()
                    };
                    request.params.tool_choice = Some(ToolChoice::auto());
                    let mut requests = InputRequests::new();
                    requests.insert("sample".to_string(), InputRequest::CreateMessage(request));
                    Ok(InputRequiredResult::new(Some(requests), Some("tools".into())).into())
                }
                Some(_) => {
                    Ok(CallToolResult::success(vec![ContentBlock::text("tools-done")]).into())
                }
            },
            // A declared form-mode request next to an undeclared URL-mode one.
            "mixed_modes" => match responses {
                None => {
                    let mut requests = InputRequests::new();
                    requests.insert("form".to_string(), elicitation_request("Name?"));
                    requests.insert("url".to_string(), url_elicitation_request());
                    Ok(InputRequiredResult::new(Some(requests), Some("mixed".into())).into())
                }
                Some(_) => {
                    Ok(CallToolResult::success(vec![ContentBlock::text("mixed-done")]).into())
                }
            },
            // Verifies the client echoes `request_state` byte-for-byte.
            "echo_state" => match responses {
                None => {
                    let mut requests = InputRequests::new();
                    requests.insert("answer".to_string(), elicitation_request("Name?"));
                    Ok(InputRequiredResult::new(Some(requests), Some(TRICKY_STATE.into())).into())
                }
                Some(_) => {
                    if state != Some(TRICKY_STATE) {
                        return Err(ErrorData::internal_error(
                            "request_state was not echoed byte-exact",
                            None,
                        ));
                    }
                    Ok(CallToolResult::success(vec![ContentBlock::text("echo-ok")]).into())
                }
            },
            _ => Ok(CallToolResult::success(vec![ContentBlock::text("noop")]).into()),
        }
    }
}

impl ServerHandler for MrtrServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        );
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.call_tool_impl(request)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match request.request_state.as_deref() {
            None => Ok(single_elicitation("prompt-1").into()),
            Some("prompt-1") => Ok(GetPromptResult::new(vec![PromptMessage::new_text(
                Role::Assistant,
                "prompt-done",
            )])
            .into()),
            Some(other) => Err(ErrorData::internal_error(
                format!("unexpected prompt state {other:?}"),
                None,
            )),
        }
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match request.request_state.as_deref() {
            None => Ok(single_elicitation("res-1").into()),
            Some("res-1") => Ok(ReadResourceResult::new(vec![ResourceContents::text(
                "resource-done",
                request.uri,
            )])
            .into()),
            Some(other) => Err(ErrorData::internal_error(
                format!("unexpected resource state {other:?}"),
                None,
            )),
        }
    }
}

/// URL-mode elicitations that reached `MrtrClient`'s handler. Only the
/// undeclared-mode tests send them, and both expect zero.
static URL_ELICITATIONS: AtomicUsize = AtomicUsize::new(0);

/// A client that fulfills every kind of MRTR input request. Elicitation fails
/// deliberately when the prompt message is `"FAIL"`.
#[derive(Default)]
struct MrtrClient {
    elicitation_calls: AtomicUsize,
}

impl ClientHandler for MrtrClient {
    fn get_info(&self) -> ClientConfig {
        client_info(ProtocolVersion::default())
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        self.elicitation_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(request, ElicitRequestParams::UrlElicitationParams { .. }) {
            URL_ELICITATIONS.fetch_add(1, Ordering::SeqCst);
        }
        if let ElicitRequestParams::FormElicitationParams { message, .. } = &request
            && message == "FAIL"
        {
            return Err(ErrorData::internal_error(
                "elicitation handler failed",
                None,
            ));
        }
        Ok(ElicitResult::new(ElicitationAction::Accept).with_content(json!({ "name": "Ferris" })))
    }

    async fn create_message(
        &self,
        _request: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        Ok(CreateMessageResult::new(
            SamplingMessage::assistant_text("Paris."),
            "test-model".into(),
        )
        .with_stop_reason(CreateMessageResult::STOP_REASON_END_TURN))
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        Ok(ListRootsResult::new(vec![Root::new("file:///workspace")]))
    }
}

// =============================================================================
// Harness
// =============================================================================

/// Capabilities of `MrtrClient` / the paired server peer: the requests the
/// MRTR tests ask for. `sampling.tools` is deliberately left undeclared so the
/// tool-enabled sampling test exercises the undeclared-capability rejection.
#[allow(deprecated)]
fn client_info(protocol_version: ProtocolVersion) -> InitializeRequestParams {
    InitializeRequestParams::new(
        ClientCapabilities::builder()
            .enable_elicitation()
            .enable_sampling()
            .enable_roots()
            .build(),
        Implementation::new("mrtr-test-client", "0.0.0"),
    )
    .with_protocol_version(protocol_version)
}

fn server_info(protocol_version: ProtocolVersion) -> InitializeResult {
    let mut info = InitializeResult::new(ServerCapabilities::builder().enable_tools().build());
    info.protocol_version = protocol_version;
    info
}

/// Runs `body` inside a `LocalSet` so `spawn_local` (used when the `local`
/// feature is active) is available, wiring up a connected client/server pair.
async fn with_pair<S, F, Fut>(
    server: S,
    client_protocol: ProtocolVersion,
    body: F,
) -> anyhow::Result<()>
where
    S: Service<RoleServer>,
    F: FnOnce(rmcp::service::RunningService<RoleClient, MrtrClient>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    tokio::task::LocalSet::new()
        .run_until(async move {
            let (server_transport, client_transport) = tokio::io::duplex(8192);
            let server_peer_info = client_info(client_protocol);
            let client_peer_info = server_info(server_peer_info.protocol_version.clone());
            let server_task = tokio::task::spawn_local(async move {
                let running = serve_directly::<RoleServer, _, _, _, _>(
                    server,
                    server_transport,
                    Some(server_peer_info),
                );
                running.waiting().await?;
                anyhow::Ok(())
            });

            let client = serve_directly::<RoleClient, _, _, _, _>(
                MrtrClient::default(),
                client_transport,
                Some(client_peer_info.into()),
            );

            let result = body(client).await;

            server_task.abort();
            result
        })
        .await
}

// =============================================================================
// Tests
// =============================================================================

#[tokio::test(flavor = "current_thread")]
async fn client_auto_fulfills_input_required_tool_call() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .call_tool(CallToolRequestParams::new("single"))
            .await?;
        assert_eq!(result.content[0].as_text().unwrap().text, "done");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn tool_macro_receives_mrtr_retry_fields() -> anyhow::Result<()> {
    with_pair(
        MacroMrtrServer,
        ProtocolVersion::V_2026_07_28,
        |client| async move {
            let arguments = serde_json::from_value(json!({ "greeting": "hello" })).unwrap();
            let result = client
                .call_tool(CallToolRequestParams::new("greet").with_arguments(arguments))
                .await?;
            assert_eq!(result.content[0].as_text().unwrap().text, "hello, Ferris");
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_macro_receives_mrtr_retry_fields() -> anyhow::Result<()> {
    with_pair(
        MacroMrtrPromptServer,
        ProtocolVersion::V_2026_07_28,
        |client| async move {
            let arguments = serde_json::from_value(json!({ "greeting": "hello" })).unwrap();
            let result = client
                .get_prompt(GetPromptRequestParams::new("greet").with_arguments(arguments))
                .await?;
            assert_eq!(
                result.messages[0].content.as_text().unwrap().text,
                "hello, Ferris"
            );
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn router_prompt_route_receives_mrtr_retry_fields() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    let router = Router::new(server).with_prompt(routed_mrtr_prompt());
    with_pair(router, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .get_prompt(GetPromptRequestParams::new("routed"))
            .await?;
        assert_eq!(
            result.messages[0].content.as_text().unwrap().text,
            "hello, Ferris"
        );
        // The route answered both rounds; the wrapped handler was never asked.
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn manual_once_returns_input_required_without_retry() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .call_tool_once(CallToolRequestParams::new("single"))
            .await?;
        assert!(matches!(result, CallToolResponse::InputRequired(_)));
        // A manual round makes exactly one server call and never retries.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn multi_round_input_required_completes() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("multi_round"), 3)
            .await?;
        assert_eq!(result.content[0].as_text().unwrap().text, "multi-done");
        // round 0 + two retries = 3 server calls.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn multiple_input_requests_fulfilled_in_one_round() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .call_tool(CallToolRequestParams::new("multi_request"))
            .await?;
        assert_eq!(result.content[0].as_text().unwrap().text, "multi-req-done");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn state_only_input_required_completes() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .call_tool(CallToolRequestParams::new("state_only"))
            .await?;
        assert_eq!(result.content[0].as_text().unwrap().text, "state-done");
        // round 0 + two state-only retries = 3 server calls.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn final_state_only_round_skips_backoff() -> anyhow::Result<()> {
    with_pair(
        MrtrServer::default(),
        ProtocolVersion::V_2026_07_28,
        |client| async move {
            let start = tokio::time::Instant::now();
            let err = client
                .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("state_only"), 1)
                .await
                .expect_err("state-only response exhausts the round cap");
            assert!(matches!(
                err,
                ServiceError::InputRequiredRoundsExceeded { max_rounds: 1 }
            ));
            assert_eq!(start.elapsed(), std::time::Duration::ZERO);
            Ok(())
        },
    )
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn max_rounds_exceeded_returns_error() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("loops"), 3)
            .await
            .expect_err("a tool that never completes must exhaust the round cap");
        assert!(matches!(
            err,
            ServiceError::InputRequiredRoundsExceeded { max_rounds: 3 }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(client.service().elicitation_calls.load(Ordering::SeqCst), 2);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn zero_max_rounds_sends_no_request() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("single"), 0)
            .await
            .expect_err("a zero round cap must stop before the first request");
        assert!(matches!(
            err,
            ServiceError::InputRequiredRoundsExceeded { max_rounds: 0 }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn final_tool_round_skips_elicitation() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("single"), 1)
            .await
            .expect_err("input-required tool response exhausts the round cap");
        assert!(matches!(
            err,
            ServiceError::InputRequiredRoundsExceeded { max_rounds: 1 }
        ));
        assert_eq!(client.service().elicitation_calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn final_prompt_round_skips_elicitation() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .get_prompt_with_mrtr_max_rounds(GetPromptRequestParams::new("p"), 1)
            .await
            .expect_err("input-required prompt response exhausts the round cap");
        assert!(matches!(
            err,
            ServiceError::InputRequiredRoundsExceeded { max_rounds: 1 }
        ));
        assert_eq!(client.service().elicitation_calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn final_resource_round_skips_elicitation() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .read_resource_with_mrtr_max_rounds(ReadResourceRequestParams::new("res://x"), 1)
            .await
            .expect_err("input-required resource response exhausts the round cap");
        assert!(matches!(
            err,
            ServiceError::InputRequiredRoundsExceeded { max_rounds: 1 }
        ));
        assert_eq!(client.service().elicitation_calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_input_required_on_final_round_returns_unexpected_response() -> anyhow::Result<()>
{
    tokio::task::LocalSet::new()
        .run_until(async {
            // A typed transport delivers the malformed result that the wire decoder rejects.
            let (client_tx, server_rx) = futures::channel::mpsc::channel(1);
            let (server_tx, client_rx) = futures::channel::mpsc::channel(1);
            let protocol = ProtocolVersion::V_2026_07_28;
            let _server = serve_directly::<RoleServer, _, _, _, _>(
                MrtrServer::default(),
                (server_tx, server_rx),
                Some(client_info(protocol.clone())),
            );
            let client = serve_directly::<RoleClient, _, _, _, _>(
                MrtrClient::default(),
                (client_tx, client_rx),
                Some(server_info(protocol).into()),
            );
            let err = client
                .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("malformed"), 1)
                .await
                .expect_err("malformed input-required response must fail validation");
            assert!(matches!(err, ServiceError::UnexpectedResponse), "{err:?}");
            Ok(())
        })
        .await
}

#[tokio::test(flavor = "current_thread")]
async fn final_round_skips_failing_input_handler() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("handler_error"), 1)
            .await
            .expect_err("input-required response exhausts the round cap");
        assert!(
            matches!(
                err,
                ServiceError::InputRequiredRoundsExceeded { max_rounds: 1 }
            ),
            "{err:?}"
        );
        assert_eq!(client.service().elicitation_calls.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn client_handler_error_propagates() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool_with_mrtr_max_rounds(CallToolRequestParams::new("handler_error"), 2)
            .await
            .expect_err("a failing input handler must fail the whole call");
        assert!(matches!(err, ServiceError::McpError(_)));
        assert_eq!(client.service().elicitation_calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn undeclared_url_elicitation_input_request_is_rejected() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool(CallToolRequestParams::new("url_elicitation"))
            .await
            .expect_err("a form-only client must not fulfill a URL-mode elicitation");
        let ServiceError::McpError(error) = err else {
            panic!("expected an MCP error, got {err:?}");
        };
        // Server refuses undeclared input requests with -32021 before the
        // client ever runs its own -32602 guard.
        assert_eq!(error.code, ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(URL_ELICITATIONS.load(Ordering::SeqCst), 0);
        Ok(())
    })
    .await
}

/// One undeclared mode fails the whole round: `InputResponses` has no per-key
/// error shape, so the declared form answer is dropped and no retry is sent.
#[tokio::test(flavor = "current_thread")]
async fn undeclared_mode_in_two_request_round_fails_whole_round() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    let calls = server.calls.clone();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool(CallToolRequestParams::new("mixed_modes"))
            .await
            .expect_err("one undeclared mode must fail the whole round");
        let ServiceError::McpError(error) = err else {
            panic!("expected an MCP error, got {err:?}");
        };
        assert_eq!(error.code, ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY);
        assert_eq!(URL_ELICITATIONS.load(Ordering::SeqCst), 0);
        // Only round 0 reached the server; the form answer was never sent.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn undeclared_tool_sampling_input_request_is_rejected() -> anyhow::Result<()> {
    // The server refuses the round with -32021 before the client's own
    // sampling-tools guard (-32602) can run.
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let err = client
            .call_tool(CallToolRequestParams::new("tool_sampling"))
            .await
            .expect_err("a client without `sampling.tools` must not fulfill tool sampling");
        let ServiceError::McpError(error) = err else {
            panic!("expected an MCP error, got {err:?}");
        };
        assert_eq!(error.code, ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY);
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn request_state_is_echoed_byte_exact() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        // The server returns an error result unless it sees TRICKY_STATE echoed
        // back unchanged, so a successful completion proves the byte-exact echo.
        let result = client
            .call_tool(CallToolRequestParams::new("echo_state"))
            .await?;
        assert_eq!(result.content[0].as_text().unwrap().text, "echo-ok");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn get_prompt_auto_fulfills_input_required() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client.get_prompt(GetPromptRequestParams::new("p")).await?;
        assert_eq!(
            result.messages[0].content.as_text().unwrap().text,
            "prompt-done"
        );
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn read_resource_auto_fulfills_input_required() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    with_pair(server, ProtocolVersion::V_2026_07_28, |client| async move {
        let result = client
            .read_resource(ReadResourceRequestParams::new("res://x"))
            .await?;
        let text = match &result.contents[0] {
            ResourceContents::TextResourceContents { text, .. } => text.clone(),
            _ => panic!("expected text resource"),
        };
        assert_eq!(text, "resource-done");
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "current_thread")]
async fn old_protocol_rejects_input_required() -> anyhow::Result<()> {
    let server = MrtrServer::default();
    // The client negotiated 2025-11-25, so the server must refuse to emit an
    // InputRequiredResult and return a protocol error instead.
    with_pair(server, ProtocolVersion::V_2025_11_25, |client| async move {
        let err = client
            .call_tool_once(CallToolRequestParams::new("single"))
            .await
            .expect_err("MRTR must be rejected for pre-2026 peers");
        match err {
            ServiceError::McpError(error) => {
                assert!(
                    error.message.contains("2026-07-28"),
                    "unexpected error message: {}",
                    error.message
                );
            }
            other => panic!("expected an McpError, got {other:?}"),
        }
        Ok(())
    })
    .await
}

#[cfg(feature = "request-state")]
#[tokio::test(flavor = "current_thread")]
async fn request_state_codec_seals_and_verifies_through_the_loop() -> anyhow::Result<()> {
    use std::sync::OnceLock;

    use rmcp::model::RequestStateCodec;

    // A shared per-process signing key, mirroring how a real server would derive one.
    const KEY: &[u8] = b"integration-signing-key-32-bytes!";
    const _: () = assert!(
        KEY.len() >= RequestStateCodec::MIN_KEY_LENGTH,
        "KEY is shorter than RequestStateCodec::MIN_KEY_LENGTH",
    );

    fn codec() -> &'static RequestStateCodec {
        static CODEC: OnceLock<RequestStateCodec> = OnceLock::new();
        CODEC.get_or_init(|| RequestStateCodec::new_unchecked(KEY))
    }

    #[derive(Clone, Default)]
    struct SealingServer;

    impl ServerHandler for SealingServer {
        fn get_info(&self) -> ServerConfig {
            let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info
        }

        async fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, ErrorData> {
            match request.request_state {
                None => {
                    let sealed = codec()
                        .seal_json(&json!({ "step": 1, "tool": request.name }))
                        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                    let mut requests = InputRequests::new();
                    requests.insert("answer".to_string(), elicitation_request("Name?"));
                    Ok(InputRequiredResult::new(Some(requests), Some(sealed)).into())
                }
                Some(sealed) => {
                    // The echoed state is untrusted; verify it before use.
                    let state: serde_json::Value = codec()
                        .open_json(&sealed)
                        .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
                    assert_eq!(state["step"], 1);
                    Ok(CallToolResult::success(vec![ContentBlock::text("sealed-done")]).into())
                }
            }
        }
    }

    tokio::task::LocalSet::new()
        .run_until(async move {
            let (server_transport, client_transport) = tokio::io::duplex(8192);
            let server_task = tokio::task::spawn_local(async move {
                let running = serve_directly::<RoleServer, _, _, _, _>(
                    SealingServer,
                    server_transport,
                    Some(client_info(ProtocolVersion::V_2026_07_28)),
                );
                running.waiting().await?;
                anyhow::Ok(())
            });

            let client = serve_directly::<RoleClient, _, _, _, _>(
                MrtrClient::default(),
                client_transport,
                Some(server_info(ProtocolVersion::V_2026_07_28).into()),
            );

            let result = client
                .call_tool(CallToolRequestParams::new("sealed"))
                .await?;
            assert_eq!(result.content[0].as_text().unwrap().text, "sealed-done");

            server_task.abort();
            anyhow::Ok(())
        })
        .await
}

// =============================================================================
// Server-side MRTR capability enforcement (2026-07-28 spec: servers MUST NOT
// send inputRequests that the client has not declared support for)
// =============================================================================

#[derive(Clone, Default)]
struct CapabilityProbeServer;

impl ServerHandler for CapabilityProbeServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let mut requests = InputRequests::new();
        match request.name.as_ref() {
            "form" => {
                requests.insert("input".into(), elicitation_request("Name?"));
            }
            "url" => {
                requests.insert("input".into(), url_elicitation_request());
            }
            "sampling" => {
                requests.insert("input".into(), sampling_request());
            }
            "sampling_tools" => {
                let mut params = CreateMessageRequestParams::new(
                    vec![SamplingMessage::user_text("Pick a tool")],
                    100,
                );
                params.tools = Some(vec![Tool::new(
                    "lookup",
                    "Look up",
                    serde_json::Map::default(),
                )]);
                params.tool_choice = Some(ToolChoice::auto());
                requests.insert(
                    "input".into(),
                    InputRequest::CreateMessage(CreateMessageRequest::new(params)),
                );
            }
            "roots" => {
                requests.insert("input".into(), roots_request());
            }
            "all" => {
                requests.insert("form".into(), elicitation_request("Name?"));
                requests.insert("url".into(), url_elicitation_request());
                requests.insert("sampling".into(), sampling_request());
                let mut params = CreateMessageRequestParams::new(
                    vec![SamplingMessage::user_text("Pick a tool")],
                    100,
                );
                params.tools = Some(vec![Tool::new(
                    "lookup",
                    "Look up",
                    serde_json::Map::default(),
                )]);
                params.tool_choice = Some(ToolChoice::auto());
                requests.insert(
                    "sampling_tools".into(),
                    InputRequest::CreateMessage(CreateMessageRequest::new(params)),
                );
                requests.insert("roots".into(), roots_request());
            }
            "state_only" => {
                return Ok(InputRequiredResult::from_request_state("only-state").into());
            }
            _ => unreachable!(),
        }
        Ok(InputRequiredResult::new(Some(requests), None).into())
    }
}

struct ProbeClient {
    caps: ClientCapabilities,
}

impl ClientHandler for ProbeClient {
    fn get_info(&self) -> ClientConfig {
        InitializeRequestParams::new(
            self.caps.clone(),
            Implementation::new("cap-probe-client", "0.0.0"),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }
}

async fn probe_tool_once(
    server: impl Service<RoleServer>,
    client_caps: ClientCapabilities,
    tool: &'static str,
) -> Result<CallToolResponse, ErrorData> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (server_transport, client_transport) = tokio::io::duplex(8192);
            let server_peer_info = InitializeRequestParams::new(
                client_caps.clone(),
                Implementation::new("cap-probe-client", "0.0.0"),
            )
            .with_protocol_version(ProtocolVersion::V_2026_07_28);
            let server_task = tokio::task::spawn_local({
                let server_peer_info = server_peer_info.clone();
                async move {
                    let running = serve_directly::<RoleServer, _, _, _, _>(
                        server,
                        server_transport,
                        Some(server_peer_info),
                    );
                    running.waiting().await?;
                    anyhow::Ok(())
                }
            });
            let client = serve_directly::<RoleClient, _, _, _, _>(
                ProbeClient {
                    caps: client_caps.clone(),
                },
                client_transport,
                Some(server_info(ProtocolVersion::V_2026_07_28).into()),
            );
            let response = client
                .call_tool_once(CallToolRequestParams::new(tool))
                .await;
            server_task.abort();
            match response {
                Ok(value) => Ok(value),
                Err(ServiceError::McpError(error)) => Err(error),
                Err(other) => panic!("expected CallToolResponse or McpError, got {other:?}"),
            }
        })
        .await
}

/// Sends one `tools/call` whose request `_meta` declares `request_caps`,
/// independently of the capabilities in the session's `initialize` / peer info.
async fn probe_tool_with_request_meta(
    server: impl Service<RoleServer>,
    session_caps: Option<ClientCapabilities>,
    request_caps: ClientCapabilities,
    tool: &'static str,
) -> Result<ServerResult, ErrorData> {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (server_transport, client_transport) = tokio::io::duplex(8192);
            let server_peer_info = session_caps.map(|caps| {
                InitializeRequestParams::new(caps, Implementation::new("cap-probe-client", "0.0.0"))
                    .with_protocol_version(ProtocolVersion::V_2026_07_28)
            });
            let server_task = tokio::task::spawn_local(async move {
                let running = serve_directly::<RoleServer, _, _, _, _>(
                    server,
                    server_transport,
                    server_peer_info,
                );
                running.waiting().await?;
                anyhow::Ok(())
            });
            let client = serve_directly::<RoleClient, _, _, _, _>(
                ProbeClient {
                    caps: ClientCapabilities::builder()
                        .enable_elicitation()
                        .enable_sampling()
                        .enable_sampling_tools()
                        .enable_roots()
                        .build(),
                },
                client_transport,
                Some(server_info(ProtocolVersion::V_2026_07_28).into()),
            );
            let mut caller_meta = RequestMetaObject::new();
            caller_meta.set_protocol_version(ProtocolVersion::V_2026_07_28);
            caller_meta.set_client_info(Implementation::new("cap-probe-client", "0.0.0"));
            caller_meta.set_client_capabilities(request_caps);
            let response = client
                .send_request_with_option(
                    ClientRequest::CallToolRequest(CallToolRequest::new(
                        CallToolRequestParams::new(tool),
                    )),
                    PeerRequestOptions::no_options().with_meta(caller_meta),
                )
                .await
                .expect("send tools/call with request metadata")
                .await_response()
                .await;
            server_task.abort();
            match response {
                Ok(value) => Ok(value),
                Err(ServiceError::McpError(error)) => Err(error),
                Err(other) => panic!("expected ServerResult or McpError, got {other:?}"),
            }
        })
        .await
}

fn missing_capability_data(err: &ErrorData) -> serde_json::Value {
    assert_eq!(err.code, ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY);
    err.data.as_ref().unwrap()["requiredCapabilities"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn server_rejects_undeclared_form_elicitation() {
    let err = probe_tool_once(CapabilityProbeServer, ClientCapabilities::default(), "form")
        .await
        .expect_err("undeclared form elicitation must be rejected by the server");
    assert_eq!(
        missing_capability_data(&err),
        json!({"elicitation": {"form": {}}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn server_rejects_undeclared_url_elicitation_for_form_only_client() {
    let form_only = ClientCapabilities::builder().enable_elicitation().build();
    let err = probe_tool_once(CapabilityProbeServer, form_only, "url")
        .await
        .expect_err("form-only client has not declared url elicitation");
    assert_eq!(
        missing_capability_data(&err),
        json!({"elicitation": {"url": {}}})
    );

    let url_only: ClientCapabilities =
        serde_json::from_value(json!({"elicitation": {"url": {}}})).unwrap();
    let err = probe_tool_once(CapabilityProbeServer, url_only.clone(), "form")
        .await
        .expect_err("url-only client has not declared form mode");
    assert_eq!(
        missing_capability_data(&err),
        json!({"elicitation": {"form": {}}})
    );

    assert!(
        probe_tool_once(CapabilityProbeServer, url_only, "url")
            .await
            .is_ok()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn server_rejects_undeclared_sampling_and_sampling_tools_and_roots() {
    let err = probe_tool_once(
        CapabilityProbeServer,
        ClientCapabilities::default(),
        "sampling",
    )
    .await
    .expect_err("undeclared sampling must be rejected");
    assert_eq!(missing_capability_data(&err), json!({"sampling": {}}));

    let err = probe_tool_once(
        CapabilityProbeServer,
        ClientCapabilities::default(),
        "sampling_tools",
    )
    .await
    .expect_err("tool-enabled sampling needs sampling.tools even without sampling");
    assert_eq!(
        missing_capability_data(&err),
        json!({"sampling": {"tools": {}}})
    );

    let plain_sampling: ClientCapabilities =
        serde_json::from_value(json!({"sampling": {}})).unwrap();
    assert!(
        probe_tool_once(CapabilityProbeServer, plain_sampling.clone(), "sampling")
            .await
            .is_ok()
    );

    let err = probe_tool_once(CapabilityProbeServer, plain_sampling, "sampling_tools")
        .await
        .expect_err("sampling without tools capability must not receive tools");
    assert_eq!(
        missing_capability_data(&err),
        json!({"sampling": {"tools": {}}})
    );

    let tools_sampling: ClientCapabilities =
        serde_json::from_value(json!({"sampling": {"tools": {}}})).unwrap();
    assert!(
        probe_tool_once(CapabilityProbeServer, tools_sampling, "sampling_tools")
            .await
            .is_ok()
    );

    let err = probe_tool_once(
        CapabilityProbeServer,
        ClientCapabilities::default(),
        "roots",
    )
    .await
    .expect_err("undeclared roots must be rejected");
    assert_eq!(missing_capability_data(&err), json!({"roots": {}}));
}

#[tokio::test(flavor = "current_thread")]
async fn server_allows_declared_elicitation_and_state_only_results() {
    let form_caps = ClientCapabilities::builder().enable_elicitation().build();
    assert!(
        probe_tool_once(CapabilityProbeServer, form_caps, "form")
            .await
            .is_ok()
    );

    assert!(
        probe_tool_once(
            CapabilityProbeServer,
            ClientCapabilities::default(),
            "state_only",
        )
        .await
        .is_ok()
    );

    let make_router = || {
        Router::new(MrtrServer::default()).with_tool(
            rmcp::handler::server::router::tool::ToolRoute::new_dyn(
                Tool::new("routed_form", "routed", serde_json::Map::default()),
                |_ctx: rmcp::handler::server::tool::ToolCallContext<'_, MrtrServer>| {
                    Box::pin(
                        async move { Ok(CallToolResponse::from(single_elicitation("router"))) },
                    )
                },
            ),
        )
    };

    let err = probe_tool_once(make_router(), ClientCapabilities::default(), "routed_form")
        .await
        .expect_err("router-dispatched tools must also be checked");
    assert_eq!(
        missing_capability_data(&err),
        json!({"elicitation": {"form": {}}})
    );

    assert!(
        probe_tool_once(
            make_router(),
            ClientCapabilities::builder().enable_elicitation().build(),
            "routed_form",
        )
        .await
        .is_ok()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn server_checks_request_meta_capabilities_not_session_capabilities() {
    // Session declared every capability, but this request's `_meta` declares
    // none: the server must read `_meta`, not `peer_info()`.
    let full_caps = ClientCapabilities::builder()
        .enable_elicitation()
        .enable_sampling()
        .enable_sampling_tools()
        .enable_roots()
        .build();
    let err = probe_tool_with_request_meta(
        CapabilityProbeServer,
        Some(full_caps),
        ClientCapabilities::default(),
        "form",
    )
    .await
    .expect_err(
        "request _meta without elicitation must be rejected even if the session declared it",
    );
    assert_eq!(
        missing_capability_data(&err),
        json!({"elicitation": {"form": {}}})
    );

    // Session declared nothing, but this request's `_meta` declares form
    // elicitation: the server must accept it.
    let result = probe_tool_with_request_meta(
        CapabilityProbeServer,
        Some(ClientCapabilities::default()),
        ClientCapabilities::builder().enable_elicitation().build(),
        "form",
    )
    .await
    .expect("request _meta declaring form elicitation must be accepted");
    assert!(matches!(result, ServerResult::InputRequiredResult(_)));

    // No session peer info at all (stateless / inline lifecycle): the check
    // still uses the request's `_meta` capabilities.
    let result = probe_tool_with_request_meta(
        CapabilityProbeServer,
        None,
        ClientCapabilities::builder().enable_elicitation().build(),
        "form",
    )
    .await
    .expect("inline request _meta declaring form elicitation must be accepted");
    assert!(matches!(result, ServerResult::InputRequiredResult(_)));

    let err = probe_tool_with_request_meta(
        CapabilityProbeServer,
        None,
        ClientCapabilities::default(),
        "form",
    )
    .await
    .expect_err("inline request _meta without elicitation must be rejected");
    assert_eq!(
        missing_capability_data(&err),
        json!({"elicitation": {"form": {}}})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn server_reports_all_missing_capabilities_in_one_error() {
    let err = probe_tool_once(CapabilityProbeServer, ClientCapabilities::default(), "all")
        .await
        .expect_err("a client with no capabilities is missing every requested capability");
    assert_eq!(
        missing_capability_data(&err),
        json!({
            "roots": {},
            "sampling": {"tools": {}},
            "elicitation": {"form": {}, "url": {}}
        })
    );

    // Declared capabilities are excluded; everything still missing is reported
    // together.
    let form_only = ClientCapabilities::builder().enable_elicitation().build();
    let err = probe_tool_once(CapabilityProbeServer, form_only, "all")
        .await
        .expect_err("form elicitation alone does not cover url, sampling tools, or roots");
    assert_eq!(
        missing_capability_data(&err),
        json!({
            "roots": {},
            "sampling": {"tools": {}},
            "elicitation": {"url": {}}
        })
    );
}
