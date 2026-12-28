//! Run with `cargo run -p rmcp --example registered_extensions --features client,server`.
//! A client layer supplies a language preference for a typed greeting request.

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, Peer, RoleClient, RoleServer, ServerHandler,
    ServiceError, ServiceExt,
    extension::{
        Client, Extension, Method, Middleware, MiddlewareFuture, Next, RegistrationError, Server,
    },
    model::{ClientRequest, GetMeta, JsonObject, ProtocolVersion, ResultType, ServerResult},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

// The extension crate shares one method contract between client and server.
const ID: &str = "com.example/greeting";
const GREET: &str = "com.example/greeting/greet";
const LANGUAGE: &str = "com.example/language";

#[derive(Serialize, Deserialize)]
struct Greet {
    name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Greeting {
    result_type: ResultType,
    greeting: String,
}

fn greet() -> Result<Method<Greet, Greeting>, RegistrationError> {
    Method::new(GREET)
}

fn greeting_server() -> Result<Extension<RoleServer>, RegistrationError> {
    Ok(
        Extension::new(ID, JsonObject::new()).request(greet()?, |params, ctx| async move {
            let hello = match ctx.meta.get(LANGUAGE).and_then(Value::as_str) {
                Some("fr") => "Bonjour",
                _ => "Hello",
            };
            Ok(Greeting {
                result_type: ResultType::COMPLETE,
                greeting: format!("{hello}, {}!", params.name),
            })
        }),
    )
}

struct Language(&'static str);

impl Middleware<RoleClient> for Language {
    fn send<'a>(
        &'a self,
        mut request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        if request.method() == GREET {
            request
                .get_meta_mut()
                .insert(LANGUAGE.into(), self.0.into());
        }
        next.run(request)
    }
}

fn greeting_client(language: &'static str) -> Extension<RoleClient> {
    Extension::new(ID, JsonObject::new()).layer(Language(language))
}

// The application registers each side before starting the connection.
struct Handler;
impl ServerHandler for Handler {}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    // A LocalSet also supports builds with rmcp's `local` feature.
    tokio::task::LocalSet::new().run_until(run()).await
}

async fn run() -> anyhow::Result<()> {
    let mut server = Server::new(Handler);
    server.register(greeting_server()?)?;
    let mut client = Client::new(());
    client.register(greeting_client("fr"))?;

    let (server_io, client_io) = tokio::io::duplex(4096);
    let server = tokio::task::spawn_local(server.build()?.serve(server_io));
    let client = client
        .build()?
        .serve_with_lifecycle(
            client_io,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    let request = Greet { name: "Ada".into() };
    let reply = greet()?.call(client.peer(), &request).await?;
    assert_eq!(reply.greeting, "Bonjour, Ada!");
    println!("{}", reply.greeting);

    let server = server.await??;
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}
