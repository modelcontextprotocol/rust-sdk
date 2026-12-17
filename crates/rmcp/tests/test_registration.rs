#![cfg(all(
    feature = "client",
    feature = "server",
    not(feature = "local"),
    feature = "transport-async-rw"
))]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, RoleClient, RoleServer, ServerHandler,
    ServiceExt,
    extension::{
        Client, Extension, Method, Middleware, MiddlewareFuture, Next, RegistrationError, Server,
    },
    model::{
        ClientRequest, JsonObject, ProtocolVersion, ServerCapabilities, ServerConfig, ServerResult,
    },
    service::RequestContext,
};
use serde_json::{Value, json};

#[derive(Default)]
struct Handler(ServerCapabilities);

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(self.0.clone())
    }
}

fn package(id: &str) -> Extension<RoleServer> {
    Extension::new(id, JsonObject::new())
}

#[test]
fn handler_capabilities_are_reserved_before_build() {
    let mut handler = Handler::default();
    handler.0.extensions = Some([("test/existing".into(), JsonObject::new())].into());
    let mut server = Server::new(handler);
    assert_eq!(
        server.register(package("test/existing")),
        Err(RegistrationError::DuplicateExtension(
            "test/existing".into()
        ))
    );
    assert!(server.build().is_ok());
}

#[test]
fn a_second_builder_cannot_replace_an_installed_stack() -> anyhow::Result<()> {
    let mut server = Server::new(Handler::default());
    server.register(package("test/first"))?;
    let configured = server.build()?.into_dyn();
    assert_eq!(
        Server::new(configured).build().err(),
        Some(RegistrationError::AlreadyConfigured)
    );
    Ok(())
}

#[test]
fn missing_dependency_prevents_startup() {
    let mut server = Server::new(Handler::default());
    server
        .register(package("test/search").requires("tools", |c| c.tools.is_some()))
        .unwrap();
    assert_eq!(
        server.build().err(),
        Some(RegistrationError::Dependency {
            extension: "test/search".into(),
            requirement: "tools".into(),
        })
    );
}

#[test]
fn a_core_capability_can_be_enabled_after_registration() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Configurable(Arc<AtomicBool>);
    impl ServerHandler for Configurable {
        fn get_info(&self) -> ServerConfig {
            if self.0.load(Ordering::Relaxed) {
                ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            } else {
                ServerConfig::new(ServerCapabilities::default())
            }
        }
    }

    let tools = Arc::new(AtomicBool::new(false));
    let mut server = Server::new(Configurable(tools.clone()));
    server.register(package("test/search").requires("tools", |c| c.tools.is_some()))?;
    tools.store(true, Ordering::Relaxed);
    server.build()?;
    Ok(())
}

struct PassThrough;
impl Middleware<RoleClient> for PassThrough {}

const PROBE: &str = "test/probe";

// Positive numbers mark entry, negative numbers mark return. Zero is the handler.
struct Trace(i8, Arc<Mutex<Vec<i8>>>);

impl Middleware<RoleServer> for Trace {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        _: &'a RequestContext<RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        if request.method() != PROBE {
            return next.run(request);
        }
        Box::pin(async move {
            self.1.lock().unwrap().push(self.0);
            let result = next.run(request).await;
            self.1.lock().unwrap().push(-self.0);
            result
        })
    }
}

#[tokio::test]
async fn registration_order_survives_a_duplicate_and_a_late_dependency() -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), round_trip()).await?
}

async fn round_trip() -> anyhow::Result<()> {
    let events = Arc::new(Mutex::new(vec![]));
    let trace = |id| Trace(id, events.clone());
    let ack = || Method::<(), Value>::new("test/ack");
    let probe = || Method::<(), Value>::new(PROBE);
    let mut server = Server::new(Handler::default());
    server.layer(trace(1));
    server.register(
        package("test/z")
            .requires("test/a", |c| {
                c.extensions
                    .as_ref()
                    .is_some_and(|e| e.contains_key("test/a"))
            })
            .layer(trace(2))
            .layer(trace(3)),
    )?;

    // A rejected package must leave neither its layer nor its method behind.
    let duplicate = package("test/z")
        .layer(trace(99))
        .request(probe()?, |_, _| async { Ok(json!({"wrong": true})) });
    assert_eq!(
        server.register(duplicate),
        Err(RegistrationError::DuplicateExtension("test/z".into()))
    );
    server.layer(trace(4));
    let log = events.clone();
    server.register(
        package("test/a")
            .layer(trace(5))
            .request(ack()?, |_, _| async { Ok(json!({})) })
            .request(probe()?, move |_, _| {
                log.lock().unwrap().push(0);
                async { Ok(json!({"ok": true})) }
            }),
    )?;
    assert_eq!(
        server.extension_ids().collect::<Vec<_>>(),
        ["test/z", "test/a"]
    );

    let (a, b) = tokio::io::duplex(4096);
    let server = tokio::spawn(server.build()?.serve(a));
    let mut client = Client::new(());
    client.layer(PassThrough);
    let client = client
        .build()?
        .serve_with_lifecycle(
            b,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;
    assert_eq!(
        probe()?.call(client.peer(), &()).await?,
        json!({"ok": true})
    );
    assert_eq!(
        *events.lock().unwrap(),
        [1, 2, 3, 4, 5, 0, -5, -4, -3, -2, -1]
    );
    // A custom acknowledgement may decode as a core empty result on the wire.
    assert_eq!(ack()?.call(client.peer(), &()).await?, json!({}));
    let server = server.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

struct Startup;

impl Middleware<RoleClient> for Startup {
    fn prepare_startup(&self, method: &str, meta: &mut rmcp::model::RequestMetaObject) {
        meta.insert("example.org/startup".into(), json!(method));
        if method == "server/discover" {
            // The SDK still supplies the actual registration and protocol version.
            meta.set_client_capabilities(Default::default());
            meta.set_protocol_version(ProtocolVersion::V_2025_11_25);
        }
    }
}

struct ObserveStartup(tokio::sync::mpsc::UnboundedSender<Value>);

impl Middleware<RoleServer> for ObserveStartup {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: &'a RequestContext<RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        if let Some(marker) = ctx.meta.get("example.org/startup") {
            if request.method() == "server/discover" {
                assert_eq!(
                    ctx.meta.protocol_version(),
                    Some(ProtocolVersion::V_2026_07_28)
                );
                assert!(
                    ctx.client_capabilities()
                        .unwrap()
                        .extensions
                        .unwrap()
                        .contains_key(PROBE)
                );
            }
            self.0.send(marker.clone()).unwrap();
        }
        next.run(request)
    }
}

#[tokio::test]
async fn startup_annotates_only_the_handshake_and_preserves_registration() -> anyhow::Result<()> {
    let discover = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    for (mode, method) in [
        (ClientLifecycleMode::Initialize, "initialize"),
        (discover, "server/discover"),
    ] {
        let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let mut server = Server::new(Handler(
            ServerCapabilities::builder().enable_tools().build(),
        ));
        server.layer(ObserveStartup(tx));
        let mut client = Client::new(());
        client.register(Extension::new(PROBE, JsonObject::new()).layer(Startup))?;
        let (a, b) = tokio::io::duplex(4096);
        let server = tokio::spawn(server.build()?.serve(a));
        let client = client.build()?.serve_with_lifecycle(b, mode).await?;
        client.list_tools(None).await?;
        assert_eq!(seen.try_recv()?, json!(method));
        assert!(seen.try_recv().is_err());
        let server = server.await??;
        client.cancel().await?;
        server.cancel().await?;
    }
    Ok(())
}
