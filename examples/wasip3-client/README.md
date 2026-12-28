# Example for WASI-p3: MCP client

An MCP client compiled to a `wasm32-wasip3` component. It connects to a remote
server over Streamable HTTP, using the `wasi:http` client import for all network
I/O, then lists the server's tools and calls `increment` if it exists. Like the
[native client example](../clients/src/streamable_http.rs), it starts with
`server/discover` (protocol `2026-07-28`) and falls back to `initialize` for
older servers.

- [`src/http_client.rs`](src/http_client.rs) implements `StreamableHttpClient` on
  top of `wasip3::http_compat`.
- [`src/support.rs`](src/support.rs) holds copies of the crate-private helpers
  rmcp's built-in clients use, so this client enforces the transport's response
  size limits and maps HTTP errors the same way.
- [`src/lib.rs`](src/lib.rs) exports `wasi:cli/run` and drives rmcp's tokio tasks
  from the component-model executor.

Build (`wasm32-wasip3` ships with Rust 1.100 and later; the repository pins an
older toolchain, so select one explicitly):

```sh
rustup toolchain install stable --target wasm32-wasip3
cargo +stable build -p wasip3-mcp-client-example --target wasm32-wasip3
```

Run against the counter example server:

```sh
cargo run -p mcp-server-examples --example servers_counter_streamhttp   # in one terminal
MCP_URL=http://127.0.0.1:8000/mcp wasmtime run \
  -S p3,http,inherit-network -W component-model-async \
  --env MCP_URL \
  target/wasm32-wasip3/debug/wasip3_mcp_client_example.wasm
```

*Note:* needs a runtime with WASI 0.3 support (tested with wasmtime 48). Change
`MCP_URL` to point at another server, and add `--env RUST_LOG=debug` to see
rmcp's logs on stderr.

## How it works

Tokio cannot block the guest to wait for host events, so `block_on` is not
usable. `drive` instead ticks a current-thread runtime
(`block_on(yield_now())`) every few milliseconds and yields to the host between
ticks; tokio tasks awaiting `wasi:http` futures are woken by the host events and
run on the next tick. This means the guest wakes up periodically while idle.

## Limitations

- No OAuth: rmcp's `auth` feature depends on reqwest.
- An SSE event over the size limit ends the stream with a generic stream error.
  rmcp's own clients use a private error type that stops the transport from
  reconnecting, so this client may try to resume the stream instead.
- Tokio supports `rt`, `sync`, `time`, `macros` and `io-util` on wasm, which is
  why this example does its networking through `wasi:http`. The child-process
  transport needs `process`, which wasm lacks. The stdio transport
  (`transport-io`) compiles with `--cfg tokio_unstable` but is untested here.
