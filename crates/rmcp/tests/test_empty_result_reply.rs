//! A spec `EmptyResult` may carry `_meta` or `resultType`; the untagged
//! `ServerResult` then decodes it as a variant other than `EmptyResult`.
//! Requests that expect an empty result still succeed.
#![allow(deprecated)]

use rmcp::{
    model::{
        InitializeResult, LoggingLevel, ProtocolVersion, ServerCapabilities, SetLevelRequestParams,
        SubscribeRequestParams, UnsubscribeRequestParams,
    },
    service::{RoleClient, ServiceError, serve_directly},
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Sends `resources/subscribe`, `resources/unsubscribe` and `logging/setLevel`
/// to a raw peer that answers each request with `reply`.
async fn empty_result_requests_with_reply(reply: Value) -> [Result<(), ServiceError>; 3] {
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
                for _ in 0..3 {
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
            let request = async {
                let peer = client.peer();
                [
                    peer.subscribe(SubscribeRequestParams::new("file:///a.txt"))
                        .await,
                    peer.unsubscribe(UnsubscribeRequestParams::new("file:///a.txt"))
                        .await,
                    peer.set_level(SetLevelRequestParams::new(LoggingLevel::Info))
                        .await,
                ]
            };
            let (_peer, results) = tokio::join!(respond, request);
            results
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
