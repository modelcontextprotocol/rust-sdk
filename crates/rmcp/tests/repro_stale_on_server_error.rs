#![cfg(not(feature = "local"))]
#![cfg(feature = "client")]

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use rmcp::{
    ClientHandler, RoleClient, RoleServer, ServerHandler,
    model::{
        CacheScope, ClientConfig, ErrorData, InitializeResult, ProtocolVersion,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, ResourceContents,
    },
    service::{RequestContext, serve_directly},
};

#[derive(Clone, Default)]
struct Server {
    calls: Arc<AtomicUsize>,
}

impl ServerHandler for Server {
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(ReadResourceResponse::Complete(
                ReadResourceResult::new(vec![ResourceContents::text("secret v1", request.uri)])
                    .with_ttl_ms(20)
                    .with_cache_scope(CacheScope::Private),
            ))
        } else {
            // The resource was deleted, or access was revoked.
            Err(ErrorData::resource_not_found("resource not found", None))
        }
    }
}

#[derive(Clone)]
struct Client;
impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info
    }
}

#[tokio::test]
async fn mcp_error_is_not_masked_by_stale_cache() {
    let (s, c) = tokio::io::duplex(4096);
    let server = Server::default();
    let calls = server.calls.clone();
    let mut server_info = InitializeResult::default();
    server_info.protocol_version = ProtocolVersion::V_2026_07_28;
    let server_handle =
        serve_directly::<RoleServer, _, _, _, _>(server, s, Some(Client.get_info()));
    let client = serve_directly::<RoleClient, _, _, _, _>(Client, c, Some(server_info.into()));

    let first = client
        .read_resource(ReadResourceRequestParams::new("file:///doc"))
        .await
        .unwrap();
    assert_eq!(first.contents.len(), 1);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let second = client
        .read_resource(ReadResourceRequestParams::new("file:///doc"))
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        second.is_err(),
        "server answered resource_not_found but the client returned stale content"
    );

    // After the authoritative rejection drops the cached entry, a subsequent
    // transport outage must not resurrect the deleted resource from stale cache.
    drop(server_handle);
    let third = client
        .read_resource(ReadResourceRequestParams::new("file:///doc"))
        .await;
    assert!(
        third.is_err(),
        "stale cache entry should have been dropped after authoritative McpError"
    );
}
