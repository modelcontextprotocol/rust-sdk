#![cfg(all(
    feature = "client",
    feature = "server",
    not(feature = "local"),
    feature = "transport-async-rw"
))]
//! A custom request sent without a `Method` has no declared result type.
//! Its reply may decode as a core result, and installing a layer must not
//! turn that reply into an error.
use std::time::Duration;

use rmcp::{
    ClientHandler, ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt,
    extension::{Client, Middleware, Server},
    model::{ClientRequest, CustomRequest, CustomResult, ServerRequest},
    service::RequestContext,
};
use serde_json::{Value, json};

const RAW: &str = "test/raw";
const ASK_CLIENT: &str = "test/ask-client";

struct PassThrough;
impl Middleware<RoleClient> for PassThrough {}
impl Middleware<RoleServer> for PassThrough {}

struct Peer;

impl ServerHandler for Peer {
    async fn on_custom_request(
        &self,
        request: CustomRequest,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        if request.method == ASK_CLIENT {
            let raw = ServerRequest::CustomRequest(CustomRequest::new(RAW, request.params));
            let reply = ctx
                .peer
                .send_request(raw)
                .await
                .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
            let reply = serde_json::to_value(reply).unwrap();
            return Ok(CustomResult::new(json!({ "client": reply })));
        }
        Ok(CustomResult::new(request.params.unwrap()))
    }
}

impl ClientHandler for Peer {
    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _: RequestContext<RoleClient>,
    ) -> Result<CustomResult, ErrorData> {
        Ok(CustomResult::new(request.params.unwrap()))
    }
}

/// Send `method` with `params`. The far end echoes the params as its result.
async fn echo(method: &str, params: Value, layers: bool) -> anyhow::Result<Value> {
    let mut server = Server::new(Peer);
    let mut client = Client::new(Peer);
    if layers {
        server.layer(PassThrough);
        client.layer(PassThrough);
    }
    let (a, b) = tokio::io::duplex(4096);
    let server = tokio::spawn(server.build()?.serve(a));
    let client = client.build()?.serve(b).await?;
    let request = ClientRequest::CustomRequest(CustomRequest::new(method, Some(params)));
    let reply = tokio::time::timeout(Duration::from_secs(30), client.send_request(request)).await?;
    let server = server.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(serde_json::to_value(reply?)?)
}

// An empty object decodes as `EmptyResult`, the other one stays a `CustomResult`.
fn replies() -> [Value; 2] {
    [json!({}), json!({"custom": true})]
}

#[tokio::test]
async fn a_client_layer_accepts_a_reply_without_a_declared_type() -> anyhow::Result<()> {
    for layers in [false, true] {
        for reply in replies() {
            assert_eq!(
                echo(RAW, reply.clone(), layers).await?,
                reply,
                "layers: {layers}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_server_layer_accepts_a_reply_without_a_declared_type() -> anyhow::Result<()> {
    for layers in [false, true] {
        for reply in replies() {
            assert_eq!(
                echo(ASK_CLIENT, reply.clone(), layers).await?,
                json!({ "client": reply }),
                "layers: {layers}"
            );
        }
    }
    Ok(())
}
