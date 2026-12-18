//! Local host setup shared by the two standalone examples.
use mcp_example_files::{Storage, client_extension, client_transport};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, ServerHandler, Service, ServiceExt,
    extension::{Client, Server},
    model::ProtocolVersion,
    service::RunningService,
};

pub async fn connect(
    handler: impl ServerHandler,
) -> Result<
    (
        Storage,
        RunningService<RoleClient, impl Service<RoleClient>>,
        impl Future<Output = Result<(), Box<dyn std::error::Error>>>,
    ),
    Box<dyn std::error::Error>,
> {
    let store = Storage::bind().await?;
    let mut server = Server::new(handler);
    server.register(store.extension())?;
    let mut client = Client::new(());
    client.register(client_extension(store.address))?;

    let (a, b) = tokio::io::duplex(8192);
    let task = tokio::spawn(server.build()?.serve(a));
    let client = client
        .build()?
        .serve_with_lifecycle(
            client_transport(b),
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await?;

    // Discovery can complete before the server has accepted a regular request.
    // Await server startup only after the example has sent its tool call.
    let shutdown = async move {
        task.await??.cancel().await?;
        Ok(())
    };
    Ok((store, client, shutdown))
}
