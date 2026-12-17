# In-memory upload extension

This example teaches request validation and shared state through one custom
JSON-RPC method, `example.org/upload/put`. It sends a JSON array of bytes and
returns the stored byte count. These method and payload names are illustrative.

Register the package once on the server builder.

```rust
use mcp_example_upload as upload;

server.register(upload::extension()?)?;
```

Once the server advertises `upload::ID`, call the method on a client peer.

```rust
let file = upload::Upload { name: "example".into(), bytes: vec![1, 2, 3] };
let receipt = upload::method()?.call(client.peer(), &file).await?;
assert_eq!(receipt.size, 3);
```

Each extension instance shares one store across its callers. Names are opaque
keys of 1–128 UTF-8 bytes. The store holds up to 16 distinct names, each with
up to 1 MiB of data. A caller can replace an existing buffer at capacity.

These checks run after JSON decoding. A production service also needs limits
before parsing, access control, per-user isolation and an appropriate transfer
protocol for larger files.

Run the [boundary and replacement tests](tests/round_trip.rs) from the SDK root.

```sh
cargo test --manifest-path extensions/upload/Cargo.toml
```
