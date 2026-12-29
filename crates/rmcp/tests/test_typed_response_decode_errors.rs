#![cfg(all(feature = "client", feature = "transport-async-rw"))]

use std::{error::Error, time::Duration};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt,
    model::{
        ArgumentInfo, CallToolRequestParams, CancelTaskParams, ClientRequest,
        CompleteRequestParams, CustomRequest, GetPromptRequestParams, GetSkillRequestParams,
        GetTaskParams, InitializeResult, ProtocolVersion, ReadResourceDirectoryRequestParams,
        ReadResourceRequestParams, Reference, RequestMetaObject, SKILLS_EXTENSION_ID,
        ServerCapabilities, ServerResult, SubscribeRequestParams, SubscriptionFilter,
        UnsubscribeRequestParams, UpdateTaskParams,
    },
    service::{ClientInitializeError, RoleClient, ServiceError, serve_directly},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    task::LocalSet,
};

async fn reply(peer: &mut BufReader<DuplexStream>, method: &str, mut response: Value) {
    let mut line = String::new();
    assert_ne!(peer.read_line(&mut line).await.unwrap(), 0);
    let request: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["method"], method);
    assert!(!request["id"].is_null(), "expected a request ID");
    response["jsonrpc"] = json!("2.0");
    response["id"] = request["id"].clone();
    peer.get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
}

fn assert_decode_error_contains(
    error: &dyn Error,
    method: &str,
    path: Option<&str>,
    expected_source: &str,
) {
    let message = error.to_string();
    let source = error
        .source()
        .and_then(|source| source.downcast_ref::<serde_json::Error>())
        .unwrap_or_else(|| panic!("expected a Serde error source, got {message}"));
    assert!(source.is_data(), "{source}");
    assert!(
        source.to_string().contains(expected_source),
        "expected {expected_source:?} in {source}",
    );
    let prefix = match path {
        Some(path) => format!("invalid {method} result at {path}: "),
        None => format!("invalid {method} result: "),
    };
    assert!(message.starts_with(&prefix), "{message}");
}

fn assert_decode_error(error: &dyn Error, method: &str, path: Option<&str>, field: &str) {
    assert_decode_error_contains(error, method, path, &format!("missing field `{field}`"));
}

#[tokio::test]
async fn list_tools_keeps_the_decode_error_and_can_read_the_next_reply() {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(InitializeResult::default().into()),
            );
            let respond = async {
                reply(
                    &mut peer,
                    "tools/list",
                    json!({
                        "result": { "tools": [
                            { "name": "valid", "inputSchema": { "type": "object" } },
                            { "name": "missing-schema" }
                        ] }
                    }),
                )
                .await;
                reply(
                    &mut peer,
                    "tools/list",
                    json!({
                        "result": { "tools": [
                            { "name": "valid", "inputSchema": { "type": "object" } }
                        ] }
                    }),
                )
                .await;
            };
            let list = async { (client.list_tools(None).await, client.list_tools(None).await) };
            let ((), (malformed, valid)) = tokio::join!(respond, list);
            let valid = valid.expect("the next well-formed reply should succeed");
            assert_eq!(valid.tools.len(), 1);
            assert_eq!(valid.tools[0].name, "valid");
            assert_decode_error(
                &malformed.unwrap_err(),
                "tools/list",
                Some("tools[1]"),
                "inputSchema",
            );
        })
        .await;
}

#[rstest::rstest]
#[case("prompts/list", json!({ "prompts": [{ "description": "missing name" }] }), Some("prompts[0]"), "name")]
#[case("resources/list", json!({ "resources": [{ "name": "missing URI" }] }), Some("resources[0]"), "uri")]
#[case("resources/templates/list", json!({ "resourceTemplates": [{ "name": "missing URI template" }] }), Some("resourceTemplates[0]"), "uriTemplate")]
#[case("prompts/list", json!({ "unexpected": true }), None, "prompts")]
#[tokio::test]
async fn other_typed_lists_keep_the_decode_error(
    #[case] method: &str,
    #[case] malformed: Value,
    #[case] path: Option<&str>,
    #[case] field: &str,
) {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(InitializeResult::default().into()),
            );
            let list = async {
                match method {
                    "prompts/list" => client.list_prompts(None).await.map(drop),
                    "resources/list" => client.list_resources(None).await.map(drop),
                    "resources/templates/list" => {
                        client.list_resource_templates(None).await.map(drop)
                    }
                    _ => unreachable!(),
                }
            };
            let ((), result) = tokio::join!(
                reply(&mut peer, method, json!({ "result": malformed })),
                list
            );
            assert_decode_error(&result.unwrap_err(), method, path, field);
        })
        .await;
}

async fn startup_error(
    lifecycle: ClientLifecycleMode,
    replies: impl IntoIterator<Item = (&'static str, Value)>,
) -> ClientInitializeError {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let respond = async {
                for (method, response) in replies {
                    reply(&mut peer, method, response).await;
                }
            };
            let ((), startup) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(respond, ().serve_with_lifecycle(transport, lifecycle))
            })
            .await
            .expect("startup should complete after the scripted replies");
            startup.expect_err("malformed startup reply should fail")
        })
        .await
}

fn malformed_initialize_reply() -> Value {
    json!({ "result": { "protocolVersion": "2025-11-25", "capabilities": {} } })
}

fn auto_lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

#[tokio::test]
async fn initialize_keeps_the_decode_error() {
    let error = startup_error(
        ClientLifecycleMode::Initialize,
        [("initialize", malformed_initialize_reply())],
    )
    .await;
    assert_decode_error(&error, "initialize", None, "serverInfo");
}

#[rstest::rstest]
#[case::discover(ClientLifecycleMode::Discover {
    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
})]
#[case::auto(auto_lifecycle())]
#[tokio::test]
async fn malformed_discovery_keeps_the_decode_error(#[case] lifecycle: ClientLifecycleMode) {
    let error = startup_error(
        lifecycle,
        [(
            "server/discover",
            json!({ "result": {
                "resultType": "complete",
                "capabilities": {},
                "ttlMs": 0,
                "cacheScope": "private"
            } }),
        )],
    )
    .await;
    assert_decode_error(&error, "server/discover", None, "supportedVersions");
}

#[tokio::test]
async fn auto_keeps_the_decode_error_when_legacy_initialize_fails() {
    let error = startup_error(
        auto_lifecycle(),
        [
            (
                "server/discover",
                json!({ "error": { "code": -32601, "message": "Method not found" } }),
            ),
            ("initialize", malformed_initialize_reply()),
        ],
    )
    .await;
    let ClientInitializeError::LegacyFallbackFailed {
        discover, fallback, ..
    } = error
    else {
        panic!("expected discovery and legacy errors, got {error}");
    };
    assert!(matches!(*discover, ClientInitializeError::JsonRpcError(_)));
    assert_decode_error(fallback.as_ref(), "initialize", None, "serverInfo");
}

#[tokio::test]
async fn known_wrong_result_and_raw_custom_result_keep_their_existing_behavior() {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(InitializeResult::default().into()),
            );
            let custom = json!({ "status": "ok", "data": [42] });
            let respond = async {
                reply(
                    &mut peer,
                    "tools/list",
                    json!({ "result": { "prompts": [] } }),
                )
                .await;
                reply(&mut peer, "example/ping", json!({ "result": custom })).await;
            };
            let request = async {
                let wrong = client.list_tools(None).await;
                let raw = client
                    .send_request(ClientRequest::CustomRequest(CustomRequest::new(
                        "example/ping",
                        None,
                    )))
                    .await;
                (wrong, raw)
            };
            let ((), (wrong, raw)) = tokio::join!(respond, request);
            assert!(matches!(wrong, Err(ServiceError::UnexpectedResponse)));
            let ServerResult::CustomResult(raw) = raw.unwrap() else {
                panic!("expected an opaque custom result");
            };
            assert_eq!(raw.0, custom);
        })
        .await;
}

fn skills_and_directory_init_result() -> InitializeResult {
    let mut init = InitializeResult::default();
    init.capabilities = serde_json::from_value::<ServerCapabilities>(json!({
        "extensions": {
            SKILLS_EXTENSION_ID: { "directoryRead": true }
        }
    }))
    .unwrap();
    init
}

#[rstest::rstest]
#[case::call_tool_missing_text(
    "tools/call",
    json!({ "content": [{ "type": "text" }] }),
    Some("content[0]"),
    "missing field `text`"
)]
#[case::call_tool_malformed_input_required(
    "tools/call",
    json!({ "resultType": "input_required" }),
    None,
    "InputRequiredResult requires at least one of inputRequests or requestState"
)]
#[case::call_tool_malformed_task(
    "tools/call",
    json!({ "resultType": "task", "taskId": "task-1" }),
    None,
    "missing field `status`"
)]
#[case::call_tool_unknown_result_type(
    "tools/call",
    json!({ "resultType": "unknown", "content": [] }),
    None,
    "CallToolResult requires resultType to be \"complete\" when present"
)]
#[case::get_prompt_missing_content(
    "prompts/get",
    json!({ "messages": [{ "role": "user" }] }),
    Some("messages[0]"),
    "missing field `content`"
)]
#[case::get_prompt_malformed_input_required(
    "prompts/get",
    json!({ "resultType": "input_required" }),
    None,
    "InputRequiredResult requires at least one of inputRequests or requestState"
)]
#[case::read_resource_missing_contents(
    "resources/read",
    json!({ "unexpected": true }),
    None,
    "missing field `contents`"
)]
#[case::read_resource_wrong_contents_type(
    "resources/read",
    json!({ "contents": "not-a-list" }),
    Some("contents"),
    "invalid type: string"
)]
#[case::read_resource_malformed_input_required(
    "resources/read",
    json!({ "resultType": "input_required" }),
    None,
    "InputRequiredResult requires at least one of inputRequests or requestState"
)]
#[case::complete_missing_values(
    "completion/complete",
    json!({ "completion": { "hasMore": false } }),
    Some("completion"),
    "missing field `values`"
)]
#[case::peer_discover_missing_versions(
    "server/discover",
    json!({
        "resultType": "complete",
        "capabilities": {},
        "ttlMs": 0,
        "cacheScope": "private"
    }),
    None,
    "missing field `supportedVersions`"
)]
#[case::get_task_missing_status(
    "tasks/get",
    json!({ "taskId": "task-1" }),
    None,
    "missing field `status`"
)]
#[case::update_task_wrong_result_type(
    "tasks/update",
    json!({ "resultType": "task" }),
    None,
    "TaskAckResult requires resultType to be \"complete\""
)]
#[case::cancel_task_unknown_field(
    "tasks/cancel",
    json!({ "resultType": "complete", "extra": 1 }),
    Some("extra"),
    "unknown field `extra`"
)]
#[case::list_skills_missing_uri(
    "skills/list",
    json!({ "skills": [{ "name": "demo" }] }),
    Some("skills[0]"),
    "missing field `uri`"
)]
#[case::get_skill_missing_uri(
    "skills/get",
    json!({ "skill": { "name": "demo" } }),
    Some("skill"),
    "missing field `uri`"
)]
#[case::read_resource_directory_missing_uri(
    "resources/directory/read",
    json!({ "resources": [{ "name": "missing URI" }] }),
    Some("resources[0]"),
    "missing field `uri`"
)]
#[case::subscribe_unknown_field(
    "resources/subscribe",
    json!({ "unexpected": true }),
    Some("unexpected"),
    "unknown field `unexpected`"
)]
#[case::subscribe_unknown_field_next_to_meta(
    "resources/subscribe",
    json!({ "_meta": {}, "unexpected": true }),
    Some("unexpected"),
    "unknown field `unexpected`"
)]
#[case::unsubscribe_unknown_field(
    "resources/unsubscribe",
    json!({ "unexpected": true }),
    Some("unexpected"),
    "unknown field `unexpected`"
)]
#[case::set_level_unknown_field(
    "logging/setLevel",
    json!({ "unexpected": true }),
    Some("unexpected"),
    "unknown field `unexpected`"
)]
#[tokio::test]
async fn other_typed_client_calls_keep_the_decode_error(
    #[case] method: &str,
    #[case] malformed: Value,
    #[case] path: Option<&str>,
    #[case] expected_source: &str,
) {
    async fn invoke(
        client: &rmcp::service::RunningService<RoleClient, ()>,
        method: &str,
    ) -> Result<(), ServiceError> {
        match method {
            "tools/call" => client
                .call_tool(CallToolRequestParams::new("demo"))
                .await
                .map(drop),
            "prompts/get" => client
                .get_prompt(GetPromptRequestParams::new("demo"))
                .await
                .map(drop),
            "resources/read" => client
                .read_resource(ReadResourceRequestParams::new("file:///a.txt"))
                .await
                .map(drop),
            "completion/complete" => client
                .complete(CompleteRequestParams::new(
                    Reference::for_prompt("demo"),
                    ArgumentInfo::new("arg", ""),
                ))
                .await
                .map(drop),
            "server/discover" => client.discover(RequestMetaObject::new()).await.map(drop),
            "tasks/get" => client
                .get_task(GetTaskParams::new("task-1"))
                .await
                .map(drop),
            "tasks/update" => {
                client
                    .update_task(UpdateTaskParams::new("task-1", Default::default()))
                    .await
            }
            "tasks/cancel" => client.cancel_task(CancelTaskParams::new("task-1")).await,
            "skills/list" => client.list_skills(None).await.map(drop),
            "skills/get" => client
                .get_skill(GetSkillRequestParams::new("skill:///demo/SKILL.md"))
                .await
                .map(drop),
            "resources/directory/read" => client
                .read_resource_directory(ReadResourceDirectoryRequestParams::new("file:///dir"))
                .await
                .map(drop),
            #[expect(deprecated)]
            "resources/subscribe" => {
                client
                    .subscribe(SubscribeRequestParams::new("file:///a.txt"))
                    .await
            }
            #[expect(deprecated)]
            "resources/unsubscribe" => {
                client
                    .unsubscribe(UnsubscribeRequestParams::new("file:///a.txt"))
                    .await
            }
            #[expect(deprecated)]
            "logging/setLevel" => {
                client
                    .set_level(rmcp::model::SetLevelRequestParams::new(
                        rmcp::model::LoggingLevel::Info,
                    ))
                    .await
            }
            _ => unreachable!("unhandled test method {method}"),
        }
    }

    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(skills_and_directory_init_result().into()),
            );
            let ((), result) = tokio::join!(
                reply(&mut peer, method, json!({ "result": malformed })),
                invoke(&client, method),
            );
            assert_decode_error_contains(&result.unwrap_err(), method, path, expected_source);
        })
        .await;
}

#[tokio::test]
async fn mrtr_peer_calls_keep_unexpected_response_for_wrong_variant_and_input_required() {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(InitializeResult::default().into()),
            );
            let input_required = json!({
                "result": {
                    "resultType": "input_required",
                    "requestState": "state-token"
                }
            });
            let respond = async {
                reply(
                    &mut peer,
                    "prompts/get",
                    json!({ "result": { "tools": [] } }),
                )
                .await;
                reply(
                    &mut peer,
                    "tools/call",
                    json!({ "result": { "prompts": [] } }),
                )
                .await;
                reply(
                    &mut peer,
                    "resources/read",
                    json!({ "result": { "tools": [] } }),
                )
                .await;
                reply(&mut peer, "prompts/get", input_required.clone()).await;
                reply(&mut peer, "tools/call", input_required.clone()).await;
                reply(&mut peer, "resources/read", input_required).await;
            };
            let call = async {
                let prompt_wrong = client
                    .peer()
                    .get_prompt(GetPromptRequestParams::new("demo"))
                    .await;
                let tool_wrong = client
                    .peer()
                    .call_tool(CallToolRequestParams::new("demo"))
                    .await;
                let resource_wrong = client
                    .peer()
                    .read_resource(ReadResourceRequestParams::new("file:///a.txt"))
                    .await;
                let prompt_mrtr = client
                    .peer()
                    .get_prompt(GetPromptRequestParams::new("demo"))
                    .await;
                let tool_mrtr = client
                    .peer()
                    .call_tool(CallToolRequestParams::new("demo"))
                    .await;
                let resource_mrtr = client
                    .peer()
                    .read_resource(ReadResourceRequestParams::new("file:///a.txt"))
                    .await;
                (
                    prompt_wrong,
                    tool_wrong,
                    resource_wrong,
                    prompt_mrtr,
                    tool_mrtr,
                    resource_mrtr,
                )
            };
            let (
                (),
                (prompt_wrong, tool_wrong, resource_wrong, prompt_mrtr, tool_mrtr, resource_mrtr),
            ) = tokio::join!(respond, call);
            assert!(matches!(
                prompt_wrong,
                Err(ServiceError::UnexpectedResponse)
            ));
            assert!(matches!(tool_wrong, Err(ServiceError::UnexpectedResponse)));
            assert!(matches!(
                resource_wrong,
                Err(ServiceError::UnexpectedResponse)
            ));
            assert!(matches!(prompt_mrtr, Err(ServiceError::UnexpectedResponse)));
            assert!(matches!(tool_mrtr, Err(ServiceError::UnexpectedResponse)));
            assert!(matches!(
                resource_mrtr,
                Err(ServiceError::UnexpectedResponse)
            ));
        })
        .await;
}

#[tokio::test]
async fn subscription_final_response_keeps_the_decode_error() {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(InitializeResult::default().into()),
            );
            let respond = async {
                let mut line = String::new();
                assert_ne!(peer.read_line(&mut line).await.unwrap(), 0);
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "subscriptions/listen");
                let id = request["id"].clone();
                let ack = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/subscriptions/acknowledged",
                    "params": {
                        "_meta": {
                            "io.modelcontextprotocol/subscriptionId": id
                        },
                        "notifications": {
                            "toolsListChanged": true
                        }
                    }
                });
                let malformed_final = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "_meta": {
                            "io.modelcontextprotocol/subscriptionId": id
                        },
                        "extra": true
                    }
                });
                peer.get_mut()
                    .write_all(format!("{ack}\n{malformed_final}\n").as_bytes())
                    .await
                    .unwrap();
            };
            let listen = async {
                let mut sub = client
                    .listen(SubscriptionFilter::builder().tools_list_changed().build())
                    .await
                    .expect("valid acknowledgment should establish the subscription");
                assert_eq!(sub.acknowledged().tools_list_changed, Some(true));
                sub.next().await
            };
            let ((), result) = tokio::join!(respond, listen);
            assert_decode_error(
                &result.unwrap_err(),
                "subscriptions/listen",
                None,
                "resultType",
            );
        })
        .await;
}

#[tokio::test]
async fn subscription_response_before_acknowledgment_keeps_the_decode_error() {
    LocalSet::new()
        .run_until(async {
            let (transport, peer) = tokio::io::duplex(4096);
            let mut peer = BufReader::new(peer);
            let client = serve_directly::<RoleClient, _, _, _, _>(
                (),
                transport,
                Some(InitializeResult::default().into()),
            );
            let ((), result) = tokio::join!(
                reply(
                    &mut peer,
                    "subscriptions/listen",
                    json!({ "result": { "extra": true } }),
                ),
                client.listen(SubscriptionFilter::builder().tools_list_changed().build()),
            );
            let error = result.expect_err("a malformed response should fail");
            assert_decode_error(&error, "subscriptions/listen", None, "resultType");
        })
        .await;
}
