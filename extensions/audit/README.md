# Request counts

This extension installs a server receive layer. The layer increments a counter
and calls `next.run(request)` once. Both successful and failed calls count.
The application and the registered layer share the counters.

```rust
use mcp_example_audit::Counts;

let counts = Counts::default();
server.register(counts.extension())?;
```

Read `counts.snapshot()` after serving requests. Core methods have individual
counters, including `server/discover`. All custom names share the `custom`
counter so peers cannot grow the map with arbitrary names. The layer stores
no parameters or credentials.

Use `server.layer(counts.clone())` instead of registration when the application
only needs local metrics and has no capability to advertise.

Run the [forwarding test](tests/round_trip.rs) from the SDK root.

```sh
cargo test --manifest-path extensions/audit/Cargo.toml
```
