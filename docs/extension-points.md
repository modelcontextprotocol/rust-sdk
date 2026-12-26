# Writing an rmcp extension (SEP-3371)

An extension crate can declare a capability, add typed JSON-RPC methods and wrap existing MCP operations. Applications choose which packages to install before serving. Existing applications can keep calling `handler.serve(transport)`.

Run the [greeting example](../crates/rmcp/examples/registered_extensions.rs) from the workspace root.

```sh
cargo run -p rmcp --example registered_extensions --features client,server
```

The example starts both ends of an in-memory connection. A client layer adds a language preference to the greeting request. The server reads it and returns `Bonjour, Ada!`.

## Register on the client and server

```rust
let mut server = Server::new(handler);
server.layer(audit);
server.register(greeting_server()?)?;
let server = server.build()?;

let mut client = Client::new(());
client.register(greeting_client("fr"))?;
let client = client.build()?;
```

Use `rmcp::extension::Server` and `Client` with your existing handlers. The example above adds an optional application audit layer. A layer by itself declares no capability. Start each configured service with the usual `serve` or client `serve_with_lifecycle` method.

- `register` checks the identifier against previous registrations and the handler's capabilities. Core method names are reserved. Requests and notifications share a namespace. A conflict rejects the entire package, including its layers.
- `extension_ids()` lists accepted packages in registration order. Application layers and package layers retain their relative positions.
- `build` rechecks the final handler capabilities and evaluates all requirements. An extension may depend on a package registered later. A missing dependency reports the extension and its requirement. Wrapping an already configured service returns `RegistrationError::AlreadyConfigured`.
- The service advertises the registered settings during negotiation and includes them in client metadata where the protocol requires it. Check `peer.peer_info()` on the client or `ctx.client_capabilities()` on the server before using an optional peer feature.

## Define the package

Publish ordinary Rust functions that return `Extension<RoleServer>` or `Extension<RoleClient>`. Declare the supported `rmcp` versions and required client or server features in the crate manifest. The extension points follow the SDK's [versioning policy](../VERSIONING.md).

Share the parameter and result types and the method name between both ends. The [example](../crates/rmcp/examples/registered_extensions.rs) derives Serde traits for `Greet` and `Greeting`.

```rust
fn greet() -> Result<Method<Greet, Greeting>, RegistrationError> {
    Method::new("com.example/greeting/greet")
}

fn greeting_server() -> Result<Extension<RoleServer>, RegistrationError> {
    Ok(Extension::new(ID, JsonObject::new()).request(greet()?, |params, ctx| async move {
        let hello = match ctx.meta.get(LANGUAGE).and_then(Value::as_str) {
            Some("fr") => "Bonjour",
            _ => "Hello",
        };
        Ok(Greeting {
            result_type: ResultType::COMPLETE,
            greeting: format!("{hello}, {}!", params.name),
        })
    }))
}
```

Use `.requires("resources", |caps| caps.resources.is_some())` for a package that depends on local resource support. For a one-way message, register a `Notice<P>` with `.notification(...)` and call `notice.send(peer, &params).await?`. The protocol version and role still govern which messages can be sent.

Use object-shaped parameters and results, or `()` for absent parameters. Custom handlers receive decoded parameters and a context with the original peer metadata. A mismatched parameter type fails before the callback runs. A custom response such as `{}` may decode as a core result. The SDK validates its serialized shape against the method's declared result type.

## Wrap a call

The client package installs a layer using `Extension::new(ID, JsonObject::new()).layer(Language("fr"))`. This layer edits only its own method and leaves other metadata intact.

```rust
impl Middleware<RoleClient> for Language {
    fn send<'a>(
        &'a self,
        mut request: ClientRequest,
        _: &'a Peer<RoleClient>,
        next: Next<'a, ClientRequest, ServerResult, ServiceError>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ServiceError>> {
        if request.method() == GREET {
            request.get_meta_mut().insert(LANGUAGE.into(), self.0.into());
        }
        next.run(request)
    }
}
```

Calling `greet()?.call(client.peer(), &request).await?` now runs the layer. To act on the result, await `next.run(request)` inside `Box::pin(async move { ... })`. Each continuation can run once. A layer can return an allowed result or error early, skipping all inner layers. Middleware cannot change a method or its response contract.

Layers run in registration order. For example, registering audit, then a package containing validation and tracing, runs audit first, validation second and tracing last. Results and errors unwind in reverse. If validation rejects the request, audit sees the error and tracing never runs. Dependencies never change the order.

Receive layers run after parsing and initial metadata validation, before custom parameter decoding and dispatch. Edit the message with `GetMeta` and nested values through their payload fields. The borrowed context retains the original metadata and local state. The final handler receives the edited metadata. Sending layers run before the SDK adds lifecycle fields, assigns IDs and serializes.

## Look up a tool during a call

Server middleware receives a `ReceiveContext<'_, RoleServer>`. It borrows the original `RequestContext` and can ask the local handler for a tool. This works on a direct call before any `tools/list`, even if the catalog is paginated or changes between rounds.

```rust
impl Middleware<RoleServer> for RequireVisibleTool {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            if let ClientRequest::CallToolRequest(call) = &request
                && ctx.get_tool(&call.params.name).await?.is_none()
            {
                return Err(ErrorData::invalid_params("unknown tool", None));
            }
            next.run(request).await
        })
    }
}
```

This example requires lookup support. A layer that only annotates known tools can forward unknown calls. Lookup does no network I/O of its own and leaves `next` available. The SDK does not cache the answer.

The default `ServerHandler::get_tool_for_request` calls `get_tool`, which `#[tool_handler]` generates. A custom handler can [override the async hook](../crates/rmcp/tests/test_extension_lookup.rs) to resolve the tool for this caller. Apply the same visibility rules as `list_tools` and authorize the actual call at dispatch. A lookup does not lock the catalog. Extensions that depend on a definition across rounds should check it again on each retry.

Lookup returns the handler's own definition. If a layer edits `tools/list`, other layers still see the unedited tool here.

## Hide data from the caller

A layer that filters a tool's result has to cover every way out of the call: structured and text content, errors, `input_required`, task handles, and the progress and log messages that pass through `notify` while the tool runs. A later `tasks/get` does not name the tool. The [guard test](../crates/rmcp/tests/test_extension_guard.rs) fills an argument on the server, hides it from every `tools/list` page and checks each message the server sends.

The SDK shapes what the outermost layer returns for the negotiated protocol version, as it does for a handler's result.

## Where middleware runs

| SEP-3371 support | Client | Server |
| --- | --- | --- |
| Registration and typed methods | `Client::register`, `Method`, `Notice` | `Server::register`, `Method`, `Notice` |
| Ordinary requests and notifications | Service and peer, including cloned peers | Service and peer, including cloned peers |
| Startup | Synchronous `prepare_startup` on each initial discovery or initialization attempt | Receive layers around discovery and initialization |
| Subscription events | `Subscription::next()` runs receive layers | `SubscriptionSink::send()` and its helpers run send layers |

During client startup the peer loop is not running yet. The startup hook can edit request metadata without making another peer request. The SDK supplies protocol version and capabilities and handles the response, fallback and correlation. Subscription setup, acknowledgments, cancellation and transport frames use SDK control paths. An event layer can suppress an item without ending a subscription. The SDK checks edited events against the accepted filter and owns the subscription ID.

Ordinary `call_tool`, `get_prompt` and `read_resource` calls pass each request and reply through middleware. A cache hit sends no request. For these methods the SDK moves parameter metadata into `GetMeta` before sending, giving runtime metadata precedence. Removing an entry removes it from the wire too.

An `input_required` response returns through the layers before the SDK starts the next round. A layer can await local work, update its own metadata and return the result. An error or a dropped future stops the continuation. The [ordinary call test](../crates/rmcp/tests/test_registered_calls.rs) exercises approval, denial and cancellation.

## Custom send loops

A layer can answer without sending a request, so the low-level methods that promise a wire handle (`send_request_with_option` and `send_cancellable_request`) bypass middleware. If you own the send loop, obtain `let stack = service.stack().clone();` before serving and use the following adapter once per round.

```rust
let reply = stack.send_with(peer, request, |req| async move {
    let handle = peer.send_request_with_option(req, options).await?;
    handle.await_response().await
}).await?;
```

Using the ordinary `peer.send_request` inside this closure would invoke the layers twice. Wait for the entire stack before deciding to continue. Preserve the host's deadline, cancellation, round limit and opaque request state. Unknown input subtypes decoded as a custom result can pass through only unchanged from the sender. The host must validate them before acting.

See the tests for [registration](../crates/rmcp/tests/test_registration.rs), [typed methods](../crates/rmcp/tests/test_sep3371.rs), [streams](../crates/rmcp/tests/test_extension_stack.rs) and [custom send loops](../crates/rmcp/tests/test_extension_rounds.rs).
