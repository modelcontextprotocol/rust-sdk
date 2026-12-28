# rmcp fuzz targets

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for the code that parses untrusted input:

| Target            | What it runs on the input                                                                     |
| ----------------- | --------------------------------------------------------------------------------------------- |
| `jsonrpc_message` | `ClientJsonRpcMessage` and `ServerJsonRpcMessage` deserialization, then a serialize roundtrip |
| `stdio_transport` | `AsyncRwTransport::receive` (the stdio read path) on chunked input with a small line limit    |
| `stdio_codec`     | `JsonRpcMessageCodec` decoding chunked input with a small maximum line length                 |
| `client_side_sse` | The HTTP client's SSE parser, on the same input whole and in chunks                           |
| `mcp_headers`     | `Mcp-Method`, `Mcp-Name` and `Mcp-Param-*` validation in `StreamableHttpService::handle`      |
| `request_state`   | `RequestStateCodec` opening arbitrary and tampered tokens                                     |

This directory is its own Cargo workspace, so the root `cargo test` and clippy don't build it.
It needs a nightly toolchain and `cargo install cargo-fuzz`.

Run from the repository root:

```sh
cargo +nightly fuzz run jsonrpc_message
cargo +nightly fuzz run stdio_transport -- -max_total_time=60
cargo +nightly fuzz run stdio_codec -- -max_total_time=60
```

The [Fuzz workflow](../.github/workflows/fuzz.yml) builds every target on pull requests and runs
each one for five minutes twice a week. It uploads crashes as the `fuzz-artifacts` artifact.

A crash is saved under `fuzz/artifacts/<target>/`. Replay it with
`cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<file>`.
