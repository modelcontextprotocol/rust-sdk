# rmcp fuzz targets

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for the code that parses untrusted input:

| Target            | What it runs on the input                                                                     |
| ----------------- | --------------------------------------------------------------------------------------------- |
| `jsonrpc_message` | `ClientJsonRpcMessage` and `ServerJsonRpcMessage` deserialization, then a serialize roundtrip |
| `stdio_transport` | `AsyncRwTransport::receive` (the stdio read path) on chunked input with a small line limit    |
| `stdio_codec`     | `JsonRpcMessageCodec` decoding chunked input with a small maximum line length                 |

This directory is its own Cargo workspace, so the root `cargo test` and clippy don't build it.
It needs a nightly toolchain and `cargo install cargo-fuzz`.

Run from the repository root:

```sh
cargo +nightly fuzz run jsonrpc_message
cargo +nightly fuzz run stdio_transport -- -max_total_time=60
cargo +nightly fuzz run stdio_codec -- -max_total_time=60
```

A crash is saved under `fuzz/artifacts/<target>/`. Replay it with
`cargo +nightly fuzz run <target> fuzz/artifacts/<target>/<file>`.
