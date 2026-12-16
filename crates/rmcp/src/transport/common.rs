#[cfg(feature = "transport-streamable-http-server-session")]
pub mod server_side_http;

pub mod http_header;

#[cfg(any(
    feature = "client-side-sse",
    feature = "server-side-http",
    all(feature = "events", any(feature = "server", feature = "client")),
))]
pub mod mcp_headers;

#[cfg(any(
    feature = "transport-streamable-http-client-reqwest",
    all(unix, feature = "transport-streamable-http-client-unix-socket")
))]
mod client_side_http;

#[cfg(feature = "__reqwest")]
mod reqwest;

// Note: This module provides SSE stream parsing and auto-reconnect utilities.
// It's used by the streamable HTTP client (which receives SSE-formatted responses),
// not the removed SSE transport. The name is historical.
// Some crate-private items are reached only from the built-in HTTP clients.
#[cfg(feature = "client-side-sse")]
#[cfg_attr(
    not(any(
        feature = "transport-streamable-http-client-reqwest",
        all(unix, feature = "transport-streamable-http-client-unix-socket")
    )),
    allow(dead_code)
)]
pub mod client_side_sse;

#[cfg(feature = "auth")]
pub mod auth;

#[cfg(all(unix, feature = "transport-streamable-http-client-unix-socket"))]
pub mod unix_socket;
