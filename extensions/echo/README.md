# Echo extension

This crate defines one custom JSON-RPC method, `example.org/echo/read`.
The client and server share the parameter type, result type and method name.

Register the package before building the server.

```rust
use mcp_example_echo as echo;
use rmcp::extension::Server;

let mut server = Server::new(handler);
server.register(echo::extension()?)?;
let service = server.build()?;
```

A client can check for `echo::ID` in the discovered server capabilities and
then call the method on an ordinary peer.

```rust
let message = echo::Echo { text: "Hello".into() };
let reply = echo::method()?.call(client.peer(), &message).await?;
assert_eq!(reply.text, "Hello");
```

Run the [in-memory round trip](tests/round_trip.rs) from the SDK root.

```sh
cargo test --manifest-path extensions/echo/Cargo.toml
```
