# rmcp-server-card

Experimental support for [MCP Server Cards](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/2127)
(SEP-2127) and [AI Catalog](https://github.com/Agent-Card/ai-catalog) discovery, built on
[`rmcp`](https://crates.io/crates/rmcp).

A Server Card is a static JSON document that tells a client how to reach a remote MCP
server before it connects: the server's identity, its HTTP endpoints, the headers and
variables those endpoints need, and the protocol versions they support. A domain
advertises its cards in an AI Catalog at `/.well-known/ai-catalog.json`.

> **Experimental.** The normative schema lives in
> [`ext-server-card`](https://github.com/modelcontextprotocol/ext-server-card), which is
> still marked experimental. This crate is `0.x` so the API can follow it; expect breaking
> changes in minor releases.

## Features

| Feature | Adds |
| --- | --- |
| *(none)* | Card and catalog types, validation, `Remote::resolve`, `ServerCard::reconcile` |
| `server` | `server::DiscoveryService`, a tower service that serves a card or catalog |
| `client` | `client::DiscoveryClient`, which fetches cards and discovers them through catalogs |
| `rustls` / `native-tls` | HTTPS for the client |

The client treats catalog and card URLs as untrusted: HTTPS only (plain HTTP to
loopback for development), no private or link-local addresses unless allowed, no
cross-origin redirects, and size and time limits.

See the `server_card_streamhttp` server example and the `server_card_discovery`
client example for a complete round trip.

## Example

```rust
use rmcp_server_card::{Input, KeyValueInput, Remote, ServerCard};

let card = ServerCard::new("com.example/weather", "1.2.0", "Forecasts by city")
    .with_title("Weather")
    .with_remote(
        Remote::streamable_http("https://mcp.example.com/mcp").with_header(KeyValueInput::new(
            "Authorization",
            Input::described("API token").required().secret(),
        )),
    );
card.validate()?;
# Ok::<(), rmcp_server_card::ValidationErrors>(())
```
