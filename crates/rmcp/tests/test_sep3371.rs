#![cfg(all(feature = "client", feature = "server", not(feature = "local")))]

//! A third-party package registers both sides using only public APIs.
use std::time::Duration;

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, RoleServer, ServerHandler, ServiceError,
    ServiceExt,
    extension::{Client, Extension, Method, Notice, Server as ServerBuilder},
    model::{
        ClientRequest, CustomRequest, ErrorCode, GetMeta, JsonObject, ProtocolVersion, ResultType,
        ServerCapabilities, ServerConfig, ServerNotification,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::mpsc, time::timeout};

const EXT: &str = "com.example/math";
const ADD: &str = "com.example/math/add";
const VERSION: &str = "com.example/math/version";
const ADDED: &str = "com.example/math/added";
const TRACE: &str = "other.example/trace";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Operands {
    a: u32,
    b: u32,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    result_type: ResultType,
    sum: u64,
    client_settings: Option<JsonObject>,
    trace: Option<Value>,
}

struct Server;

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

#[tokio::test]
async fn typed_extension_crosses_discovery_and_duplex_transport() -> anyhow::Result<()> {
    timeout(Duration::from_secs(10), round_trip()).await?
}

async fn round_trip() -> anyhow::Result<()> {
    let mut server = ServerBuilder::new(Server);
    let mut client = Client::new(());
    let (sent, mut received) = mpsc::unbounded_channel();
    let settings = JsonObject::from_iter([("version".into(), json!(1))]);
    server.register(
        Extension::<RoleServer>::new(EXT, settings.clone())
            .request(
                Method::<Operands, Receipt>::new(ADD)?,
                |input, ctx| async move {
                    Ok(Receipt {
                        result_type: ResultType::COMPLETE,
                        sum: u64::from(input.a) + u64::from(input.b),
                        client_settings: ctx
                            .client_capabilities()
                            .and_then(|caps| caps.extensions?.remove(EXT)),
                        trace: ctx.meta.get(TRACE).cloned(),
                    })
                },
            )
            .request(Method::<(), Value>::new(VERSION)?, |(), _| async {
                Ok(json!({"resultType":"complete", "version":1}))
            }),
    )?;
    client.register(
        Extension::<RoleClient>::new(EXT, JsonObject::new()).notification(
            Notice::<Operands>::new(ADDED)?,
            move |params, ctx| {
                let _ = sent.send((params, ctx.meta.get(TRACE).cloned()));
                async { Ok(()) }
            },
        ),
    )?;
    let (server_io, client_io) = tokio::io::duplex(4096);
    let server = server.build()?;
    let client = client.build()?;
    // Discovery is a bootstrap probe. The server selects its lifecycle and
    // returns its handle only on the first ordinary request.
    let server_task = tokio::spawn(server.serve(server_io));
    let client = client
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;
    let peer = client.peer_info().expect("server discovery");
    assert_eq!(peer.protocol_version, ProtocolVersion::V_2026_07_28);
    assert_eq!(
        peer.capabilities
            .extensions
            .as_ref()
            .and_then(|map| map.get(EXT)),
        Some(&settings)
    );

    // Discover mode injects required _meta even when the method has no parameters.
    let version = Method::<(), Value>::new(VERSION)?;
    assert_eq!(
        version.call(client.peer(), &()).await?,
        json!({"resultType":"complete", "version":1})
    );

    let server = server_task.await??;
    let input = Operands { a: 5, b: 8 };
    let add = Method::<Operands, Receipt>::new(ADD)?;
    let expected = Receipt {
        result_type: ResultType::COMPLETE,
        sum: 13,
        client_settings: Some(JsonObject::new()),
        trace: None,
    };
    assert_eq!(add.call(client.peer(), &input).await?, expected);

    let trace = json!({"tags": ["unknown", 2]});
    let mut req: ClientRequest = add.request(&input)?;
    req.get_meta_mut().insert(TRACE.to_owned(), trace.clone());
    assert_eq!(
        add.decode(client.send_request(req).await?)?,
        Receipt {
            trace: Some(trace.clone()),
            ..expected
        }
    );

    let added = Notice::<Operands>::new(ADDED)?;
    added.send(server.peer(), &input).await?;
    assert_eq!(received.recv().await, Some((input, None)));
    let mut notification: ServerNotification = added.notification(&input)?;
    notification
        .get_meta_mut()
        .insert(TRACE.to_owned(), trace.clone());
    server.send_notification(notification).await?;
    assert_eq!(received.recv().await, Some((input, Some(trace))));

    // A malformed peer must not reach the typed callback or poison future calls.
    let wrong = CustomRequest::new(ADD, Some(json!({"a":"bad","b":8})));
    assert!(matches!(
        client.send_request(wrong.into()).await,
        Err(ServiceError::McpError(error)) if error.code == ErrorCode::INVALID_PARAMS
    ));
    let wrong_result = Method::<Operands, Operands>::new(ADD)?;
    assert!(matches!(
        wrong_result.call(client.peer(), &input).await,
        Err(ServiceError::UnexpectedResponse)
    ));
    assert!(client.list_tools(None).await?.tools.is_empty());
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
