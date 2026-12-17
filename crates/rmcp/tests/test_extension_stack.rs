#![cfg(all(
    feature = "client",
    feature = "server",
    not(feature = "local"),
    feature = "transport-async-rw"
))]
//! Exercise the checked public API as an external package.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, Peer, RoleClient, RoleServer, ServerHandler,
    ServiceError, ServiceExt,
    extension::{
        Client, Extension, Method, Middleware, MiddlewareFuture, Next, Notice, RegistrationError,
        Server,
    },
    model::{
        ClientRequest, CustomRequest, CustomResult, GetMeta, JsonObject, ListToolsRequest,
        ProtocolVersion, RequestId, ServerCapabilities, ServerConfig, ServerNotification,
        ServerResult, SubscriptionFilter,
    },
    service::{
        NotificationContext, RequestContext, SubscriptionContext, SubscriptionEnd,
        SubscriptionSendError,
    },
};
use serde_json::{Value, json};

#[test]
fn registration_is_atomic_across_methods_and_capabilities() {
    const NAME: &str = "com.example/something";
    let mut client = Client::new(());
    for name in [
        "tools/call",
        "subscriptions/listen",
        "notifications/message",
        "roots/list",
        "server/discover",
    ] {
        assert!(Method::<(), Value>::new(name).is_err());
        assert!(Notice::<()>::new(name).is_err());
    }
    let a = Extension::<RoleClient>::new("com.example/A", JsonObject::new())
        .requires("B", |caps| {
            caps.extensions
                .as_ref()
                .unwrap()
                .contains_key("com.example/B")
        })
        .request(Method::<(), Value>::new(NAME).unwrap(), |_, _| async {
            Ok(json!({}))
        });
    client.register(a).unwrap();
    let b = Extension::new("com.example/B", JsonObject::new())
        .notification(Notice::<()>::new(NAME).unwrap(), |_, _| async { Ok(()) });
    assert!(matches!(
        client.register(b),
        Err(RegistrationError::DuplicateMethod { .. })
    ));
    assert_eq!(client.extension_ids().len(), 1);
    client
        .register(Extension::new("com.example/B", JsonObject::new()))
        .unwrap();
    assert!(
        client
            .register(Extension::new("com.example/B", JsonObject::new()))
            .is_err()
    );
    let caps = rmcp::Service::get_info(&client.build().unwrap()).capabilities;
    assert_eq!(caps.extensions.unwrap().len(), 2);
}

type Log = Arc<Mutex<Vec<&'static str>>>;
struct Guard(Log);
impl Drop for Guard {
    fn drop(&mut self) {
        self.0.lock().unwrap().push("dropped");
    }
}

struct Trace(&'static str, &'static str, Log);
impl Middleware<RoleClient> for Trace {
    fn send<'a>(
        &'a self,
        mut request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        Box::pin(async move {
            self.2.lock().unwrap().push(self.0);
            request
                .get_meta_mut()
                .insert(self.0.to_owned(), json!(true));
            let result = match request.method() {
                "tools/list" | "test/wrong" => {
                    Ok(CustomResult::new(json!({"incorrect":42})).into())
                }
                "test/pending" => {
                    let _guard = Guard(self.2.clone());
                    if self.0 == "inner" {
                        std::future::pending().await
                    } else {
                        next.run(request).await
                    }
                }
                "test/early" if self.0 == "outer" => Err(ServiceError::UnexpectedResponse),
                "test/rewrite" => {
                    next.run(CustomRequest::new("test/other", None).into())
                        .await
                }
                _ => next.run(request).await,
            };
            self.2.lock().unwrap().push(self.1);
            result
        })
    }
}

struct Check(AtomicUsize);
impl Middleware<RoleServer> for Check {
    fn receive<'a>(
        &'a self,
        mut request: ClientRequest,
        _: &'a RequestContext<RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        request
            .get_meta_mut()
            .insert("test/server".to_owned(), json!(true));
        next.run(request)
    }

    fn notify<'a>(
        &'a self,
        mut message: ServerNotification,
        _: &'a Peer<RoleServer>,
        next: Next<'a, ServerNotification, (), ServiceError>,
    ) -> MiddlewareFuture<'a, Result<(), ServiceError>> {
        match &mut message {
            ServerNotification::ResourceUpdatedNotification(update) => {
                if update.params.uri == "file:///server" {
                    update.params.uri = "file:///outside".into();
                }
            }
            ServerNotification::ToolListChangedNotification(_) => {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Box::pin(async { Ok(()) });
                }
                message.get_meta_mut().insert("test/sent".into(), json!(n));
                // The sink must bind the real ID after the layers run.
                message
                    .get_meta_mut()
                    .set_subscription_id(RequestId::Number(-1));
            }
            _ => panic!("unexpected subscription control message"),
        }
        next.run(message)
    }
}

struct Filter(AtomicUsize);
impl Middleware<RoleClient> for Filter {
    fn receive_notification<'a>(
        &'a self,
        mut message: ServerNotification,
        _: &'a NotificationContext<RoleClient>,
        next: Next<'a, ServerNotification, (), ErrorData>,
    ) -> MiddlewareFuture<'a, Result<(), ErrorData>> {
        if let ServerNotification::ResourceUpdatedNotification(update) = &mut message {
            update.params.uri = "file:///outside".into();
            return next.run(message);
        }
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Box::pin(async { Ok(()) });
        }
        message
            .get_meta_mut()
            .insert("test/count".to_owned(), json!(n));
        next.run(message)
    }
}

struct Handler;
impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .enable_resources()
                .enable_resources_subscribe()
                .build(),
        )
    }
    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        Some(requested.supported_by(&ServerHandler::get_info(self).capabilities))
    }
    async fn listen(&self, ctx: SubscriptionContext) -> Result<(), ErrorData> {
        if ctx.accepted().tools_list_changed == Some(true) {
            for _ in 0..4 {
                ctx.sink().notify_tool_list_changed().await.unwrap();
            }
        } else {
            assert!(matches!(
                ctx.sink().notify_resource_updated("file:///server").await,
                Err(SubscriptionSendError::Service(ServiceError::McpError(_)))
            ));
            ctx.sink()
                .notify_resource_updated("file:///client")
                .await
                .unwrap();
        }
        Ok(())
    }
}

#[tokio::test]
async fn around_order_metadata_early_exit_and_incremental_notifications() -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(10), run_stack()).await?
}

async fn run_stack() -> anyhow::Result<()> {
    let log = Log::default();
    let mut client = Client::new(());
    client.layer(Trace("outer", "last", log.clone()));
    client.register(
        Extension::new("test/client", JsonObject::new())
            .layer(Trace("inner", "first", log.clone()))
            .layer(Filter(AtomicUsize::new(0))),
    )?;
    let client = client.build()?;
    let method = || Method::<(), Value>::new("test/meta").unwrap();
    let mut server = Server::new(Handler);
    server.register(
        Extension::<RoleServer>::new("test/server", JsonObject::new())
            .layer(Check(AtomicUsize::new(0)))
            .request(method(), |_, ctx| async move {
                let seen =
                    ["outer", "inner", "test/server", "unknown"].map(|key| ctx.meta.get(key));
                Ok(json!({"seen": seen}))
            }),
    )?;
    let (a, b) = tokio::io::duplex(8192);
    let server = tokio::spawn(server.build()?.serve(a));
    let client = client
        .serve_with_lifecycle(
            b,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;
    let mut request: ClientRequest = method().request(&())?;
    request
        .get_meta_mut()
        .insert("unknown".to_owned(), json!(42));
    let peer = client.peer();
    let result = peer.send_request(request).await?;
    let server = server.await??;
    assert_eq!(
        method().decode(result)?,
        json!({"seen":[true,true,true,42]})
    );
    assert_eq!(*log.lock().unwrap(), ["outer", "inner", "first", "last"]);
    log.lock().unwrap().clear();
    assert!(
        peer.send_request(CustomRequest::new("test/early", None).into())
            .await
            .is_err()
    );
    assert_eq!(*log.lock().unwrap(), ["outer", "last"]);
    let rewrite = CustomRequest::new("test/rewrite", None);
    assert!(matches!(
        peer.send_request(rewrite.into()).await,
        Err(ServiceError::McpError(e)) if e.message == "middleware changed method"
    ));
    assert!(matches!(
        peer.send_request(ListToolsRequest::default().into()).await,
        Err(ServiceError::UnexpectedResponse)
    ));
    #[derive(serde::Deserialize)]
    struct Expected {
        #[serde(rename = "expected")]
        _expected: String,
    }
    let bad = Method::<(), Expected>::new("test/wrong")?;
    assert!(matches!(
        peer.send_request(bad.request(&())?).await,
        Err(ServiceError::UnexpectedResponse)
    ));
    log.lock().unwrap().clear();
    {
        let request = CustomRequest::new("test/pending", None);
        let future = peer.send_request(request.into());
        tokio::pin!(future);
        assert!(futures::poll!(&mut future).is_pending());
    }
    assert_eq!(
        *log.lock().unwrap(),
        ["outer", "inner", "dropped", "dropped"]
    );
    let mut stream = client
        .listen(SubscriptionFilter::builder().tools_list_changed().build())
        .await?;
    // The first event is suppressed on send and the second on receive.
    for i in [1, 2] {
        let msg = stream.next().await?.unwrap();
        assert_eq!(msg.get_meta().subscription_id().as_ref(), Some(stream.id()));
        assert_eq!(msg.get_meta().get("test/sent"), Some(&json!(i + 1)));
        assert_eq!(msg.get_meta().get("test/count"), Some(&json!(i)));
    }
    assert!(stream.next().await?.is_none());
    assert!(matches!(stream.end(), Some(SubscriptionEnd::Graceful(_))));

    // Re-check the URI after middleware on both sides of the wire.
    let mut resources = client
        .listen(
            SubscriptionFilter::builder()
                .resource_subscriptions(["file:///server", "file:///client"])
                .build(),
        )
        .await?;
    assert!(matches!(
        resources.next().await,
        Err(ServiceError::UnexpectedResponse)
    ));
    assert_eq!(resources.end(), Some(&SubscriptionEnd::Abrupt));
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
