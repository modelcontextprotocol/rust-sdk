//! A spec `EmptyResult` may carry `_meta` or `resultType`; the untagged
//! `ServerResult` then decodes it as a variant other than `EmptyResult`.
//! Requests that expect an empty result still succeed.
#![allow(deprecated)]

use rmcp::{
    model::{
        CancelTaskParams, InitializeResult, InputResponses, LoggingLevel, ProtocolVersion,
        ServerCapabilities, SetLevelRequestParams, SubscribeRequestParams,
        UnsubscribeRequestParams, UpdateTaskParams,
    },
    service::{Peer, RoleClient, ServiceError, serve_directly},
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Runs `requests` against a raw peer that answers each of the `N` requests
/// with `reply`.
async fn requests_with_reply<const N: usize, Fut>(
    reply: Value,
    requests: impl FnOnce(Peer<RoleClient>) -> Fut,
) -> [Result<(), ServiceError>; N]
where
    Fut: Future<Output = [Result<(), ServiceError>; N]>,
{
    tokio::task::LocalSet::new()
        .run_until(async move {
            let (client_transport, server_transport) = tokio::io::duplex(4096);
            let (read, mut write) = tokio::io::split(server_transport);
            let server = InitializeResult::new(
                ServerCapabilities::builder()
                    .enable_logging()
                    .enable_resources()
                    .enable_resources_subscribe()
                    .build(),
            )
            .with_protocol_version(ProtocolVersion::V_2025_11_25);
            let client =
                serve_directly::<RoleClient, _, _, _, _>((), client_transport, Some(server.into()));

            let respond = async {
                let mut lines = BufReader::new(read).lines();
                for _ in 0..N {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let response =
                        json!({ "jsonrpc": "2.0", "id": request["id"], "result": reply });
                    write
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
                // Keep the transport open until the client has read the replies.
                (lines, write)
            };
            let (_peer, results) = tokio::join!(respond, requests(client.peer().clone()));
            results
        })
        .await
}

/// Sends `resources/subscribe`, `resources/unsubscribe` and `logging/setLevel`.
async fn empty_result_requests_with_reply(reply: Value) -> [Result<(), ServiceError>; 3] {
    requests_with_reply(reply, |peer| async move {
        [
            peer.subscribe(SubscribeRequestParams::new("file:///a.txt"))
                .await,
            peer.unsubscribe(UnsubscribeRequestParams::new("file:///a.txt"))
                .await,
            peer.set_level(SetLevelRequestParams::new(LoggingLevel::Info))
                .await,
        ]
    })
    .await
}

/// Sends `tasks/update` and `tasks/cancel`, whose acks are empty results too.
async fn task_requests_with_reply(reply: Value) -> [Result<(), ServiceError>; 2] {
    requests_with_reply(reply, |peer| async move {
        [
            peer.update_task(UpdateTaskParams::new("task-1", InputResponses::new()))
                .await,
            peer.cancel_task(CancelTaskParams::new("task-1")).await,
        ]
    })
    .await
}

#[tokio::test]
async fn empty_result_requests_should_accept_empty_reply() {
    for result in empty_result_requests_with_reply(json!({})).await {
        result.unwrap();
    }
}

#[tokio::test]
async fn empty_result_requests_should_accept_meta_only_reply() {
    let reply = json!({ "_meta": { "example.com/replica": "r1" } });
    for result in empty_result_requests_with_reply(reply).await {
        result.unwrap();
    }
}

#[tokio::test]
async fn task_requests_should_accept_meta_only_reply() {
    let reply = json!({ "_meta": { "example.com/replica": "r1" } });
    for result in task_requests_with_reply(reply).await {
        result.unwrap();
    }
}

#[tokio::test]
async fn empty_result_requests_should_accept_result_type_reply() {
    let reply = json!({ "resultType": "complete", "_meta": { "example.com/replica": "r1" } });
    for result in empty_result_requests_with_reply(reply).await {
        result.unwrap();
    }
}

#[tokio::test]
async fn empty_result_requests_should_reject_unrelated_reply() {
    for result in empty_result_requests_with_reply(json!({ "tools": [], "_meta": {} })).await {
        assert!(matches!(result, Err(ServiceError::UnexpectedResponse)));
    }
}

#[tokio::test]
async fn task_requests_should_reject_unrelated_reply() {
    for result in task_requests_with_reply(json!({ "tools": [], "_meta": {} })).await {
        assert!(matches!(result, Err(ServiceError::UnexpectedResponse)));
    }
}
