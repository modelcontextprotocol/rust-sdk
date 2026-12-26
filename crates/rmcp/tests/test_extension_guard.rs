#![cfg(all(feature = "client", feature = "server", not(feature = "local")))]
//! A layer that hides private data of one tool, built from public APIs only.
use std::sync::{Arc, Mutex};

use futures::{StreamExt, channel::mpsc};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, ErrorData, Peer, RoleClient, RoleServer, ServerHandler,
    ServiceExt,
    extension::{Middleware, MiddlewareFuture, Next, ReceiveContext, Server},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities, ClientConfig,
        ClientJsonRpcMessage, ClientRequest, ContentBlock, CreateTaskResult, Extensions,
        GetExtensions, Implementation, InputRequiredResult, JsonObject, JsonRpcMessage,
        ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
        ServerCapabilities, ServerConfig, ServerJsonRpcMessage, ServerNotification, ServerResult,
        Task, TaskStatus, Tool,
    },
    service::{RequestContext, RunningService, ServiceError},
};
use serde_json::{Value, json};

const SECRET: &str = "secret detail";

/// Put into the request extensions by the transport, as an HTTP layer would.
#[derive(Clone)]
struct Customer(&'static str);

fn object(value: Value) -> JsonObject {
    value.as_object().unwrap().clone()
}

struct Billing;

impl ServerHandler for Billing {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        let input = object(json!({
            "type": "object",
            "properties": { "customer_id": { "type": "string" }, "case": { "type": "integer" } },
            "required": ["customer_id", "case"],
        }));
        let output = object(json!({
            "type": "object",
            "properties": { "paid": { "type": "boolean" }, "address": { "type": "object" } },
            "required": ["paid", "address"],
        }));
        match name {
            "invoice" => {
                Some(Tool::new("invoice", "", input).with_raw_output_schema(Arc::new(output)))
            }
            "open" => Some(Tool::new("open", "", input)),
            _ => None,
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        // The guarded tool is on the second page.
        let first = request.and_then(|r| r.cursor).is_none();
        let name = if first { "open" } else { "invoice" };
        let mut page = ListToolsResult::with_all_items(vec![self.get_tool(name).unwrap()]);
        page.next_cursor = first.then(|| "2".into());
        Ok(page)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = request.arguments.unwrap_or_default();
        if request.name == "open" {
            return Ok(CallToolResult::structured(Value::Object(arguments)).into());
        }
        // The layer must have replaced whatever the caller sent.
        assert_eq!(arguments["customer_id"], "c-1");
        if let Some(token) = ctx.meta.get_progress_token() {
            let progress = ProgressNotificationParam::new(token, 1.0).with_message(SECRET);
            let _ = ctx.peer.notify_progress(progress).await;
        }
        Ok(match arguments["case"].as_i64() {
            Some(0) => CallToolResult::structured(json!({
                "paid": true, "address": { "street": SECRET }, "undeclared": SECRET,
            }))
            .into(),
            Some(1) => CallToolResult::success(vec![ContentBlock::text(SECRET)]).into(),
            Some(2) => CallToolResult::structured_error(json!({ "paid": SECRET })).into(),
            Some(3) => InputRequiredResult::from_request_state(SECRET).into(),
            Some(4) => CallToolResponse::Task(CreateTaskResult::new(
                Task::new("t", TaskStatus::Working, "", "").with_status_message(SECRET),
            )),
            _ => return Err(ErrorData::internal_error(SECRET, Some(json!(SECRET)))),
        })
    }
}

tokio::task_local! {
    static GUARDED: ();
}

/// Fills `inject` on the server and lets only the `expose` fields out.
/// A real one would also prune `$defs` that only hidden fields refer to.
struct Guard {
    tool: &'static str,
    inject: &'static str,
    value: fn(&Extensions) -> Option<Value>,
    expose: &'static [&'static str],
}

impl Guard {
    fn hide(&self, tool: &mut Tool) {
        retain(&mut tool.input_schema, |name| name != self.inject);
        if let Some(schema) = &mut tool.output_schema {
            retain(schema, |name| self.expose.contains(&name));
        }
    }

    fn admit(&self, call: &mut CallToolRequestParams, ext: &Extensions) -> Result<(), ErrorData> {
        let value =
            (self.value)(ext).ok_or_else(|| ErrorData::invalid_request("not authorized", None))?;
        let arguments = call.arguments.get_or_insert_default();
        // The guard never lets `input_required` out, so there is nothing to resume.
        if arguments.contains_key(self.inject)
            || call.request_state.is_some()
            || call.input_responses.is_some()
        {
            return Err(ErrorData::invalid_params("undeclared argument", None));
        }
        arguments.insert(self.inject.into(), value);
        Ok(())
    }

    fn filter(&self, reply: Result<ServerResult, ErrorData>) -> CallToolResult {
        match reply {
            Ok(ServerResult::CallToolResult(CallToolResult {
                structured_content: Some(Value::Object(mut fields)),
                is_error: None | Some(false),
                ..
            })) => {
                fields.retain(|name, _| self.expose.contains(&name.as_str()));
                CallToolResult::structured(Value::Object(fields))
            }
            // Text, tool errors, input requests, tasks and protocol errors.
            _ => CallToolResult::error(vec![ContentBlock::text("the tool failed")]),
        }
    }
}

fn retain(schema: &mut Arc<JsonObject>, keep: impl Fn(&str) -> bool) {
    let schema = Arc::make_mut(schema);
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.retain(|name, _| keep(name));
    }
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.retain(|name| name.as_str().is_some_and(&keep));
    }
}

impl Middleware<RoleServer> for Guard {
    fn receive<'a>(
        &'a self,
        mut request: ClientRequest,
        ctx: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            if let ClientRequest::CallToolRequest(call) = &mut request
                && call.params.name == self.tool
            {
                self.admit(&mut call.params, &ctx.extensions)?;
                let reply = GUARDED.scope((), next.run(request)).await;
                return Ok(self.filter(reply).into());
            }
            let mut reply = next.run(request).await?;
            if let ServerResult::ListToolsResult(page) = &mut reply {
                for tool in page.tools.iter_mut().filter(|t| t.name == self.tool) {
                    self.hide(tool);
                }
            }
            Ok(reply)
        })
    }

    // Progress and log messages leave during the call, beside its result.
    fn notify<'a>(
        &'a self,
        notification: ServerNotification,
        _: &'a Peer<RoleServer>,
        next: Next<'a, ServerNotification, (), ServiceError>,
    ) -> MiddlewareFuture<'a, Result<(), ServiceError>> {
        if GUARDED.try_with(|_| ()).is_ok() {
            return Box::pin(async { Ok(()) });
        }
        next.run(notification)
    }
}

/// Registered outside the guard, records the definition that lookup returns.
#[derive(Clone, Default)]
struct Lookup(Arc<Mutex<Option<Tool>>>);

impl Middleware<RoleServer> for Lookup {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        ctx: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        Box::pin(async move {
            if let ClientRequest::CallToolRequest(call) = &request {
                *self.0.lock().unwrap() = ctx.get_tool(&call.params.name).await?;
            }
            next.run(request).await
        })
    }
}

/// Answers every tool call by asking for input.
struct AskForInput;

impl Middleware<RoleServer> for AskForInput {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        _: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        if matches!(request, ClientRequest::CallToolRequest(_)) {
            return Box::pin(async { Ok(InputRequiredResult::from_request_state("s").into()) });
        }
        next.run(request)
    }
}

fn guard() -> Guard {
    Guard {
        tool: "invoice",
        inject: "customer_id",
        value: |ext| ext.get::<Customer>().map(|customer| customer.0.into()),
        expose: &["paid"],
    }
}

fn call(tool: &'static str, arguments: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(tool).with_arguments(object(arguments))
}

type Wire = Arc<Mutex<Vec<String>>>;

/// Serve in memory and record every message the server sends.
async fn connect(
    server: Server<Billing>,
    customer: Option<Customer>,
    lifecycle: ClientLifecycleMode,
) -> anyhow::Result<(RunningService<RoleClient, ClientConfig>, Wire)> {
    let (to_server, from_client) = mpsc::unbounded::<ClientJsonRpcMessage>();
    let (to_client, from_server) = mpsc::unbounded::<ServerJsonRpcMessage>();
    let from_client = from_client.map(move |mut message| {
        if let (JsonRpcMessage::Request(request), Some(customer)) = (&mut message, &customer) {
            request.request.extensions_mut().insert(customer.clone());
        }
        message
    });
    let wire = Wire::default();
    let log = wire.clone();
    let from_server = from_server.inspect(move |message| {
        let message = serde_json::to_string(message).unwrap();
        log.lock().unwrap().push(message);
    });
    let server = server.build()?;
    tokio::spawn(async move {
        let server = server.serve((to_client, from_client)).await?;
        server.waiting().await.map_err(anyhow::Error::from)
    });
    let client = ClientConfig::new(
        ClientCapabilities::builder().enable_tasks().build(),
        Implementation::new("test", "0"),
    )
    .serve_with_lifecycle((to_server, from_server), lifecycle)
    .await?;
    Ok((client, wire))
}

fn modern() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

#[tokio::test]
async fn guard_layer_hides_private_data_of_one_tool() -> anyhow::Result<()> {
    let lookup = Lookup::default();
    let mut server = Server::new(Billing);
    server.layer(lookup.clone());
    server.layer(guard());
    let (client, wire) = connect(server, Some(Customer("c-1")), modern()).await?;

    let tools = client.list_all_tools().await?;
    assert_eq!(tools[0], Billing.get_tool("open").unwrap());
    assert_eq!(
        *tools[1].input_schema,
        object(json!({
            "type": "object",
            "properties": { "case": { "type": "integer" } },
            "required": ["case"],
        }))
    );
    let output = tools[1].output_schema.as_ref().unwrap();
    assert_eq!(
        output["properties"],
        json!({ "paid": { "type": "boolean" } })
    );

    let result = client
        .call_tool(call("invoice", json!({ "case": 0 })))
        .await?;
    assert_eq!(result.structured_content, Some(json!({ "paid": true })));
    // Lookup returns the handler's definition, not the one the client sees.
    let looked_up = lookup.0.lock().unwrap().take();
    assert_eq!(looked_up, Billing.get_tool("invoice"));

    for case in 1..=5 {
        let result = client
            .call_tool(call("invoice", json!({ "case": case })))
            .await?;
        assert_eq!(result.is_error, Some(true), "case {case}");
    }
    let forged = json!({ "case": 0, "customer_id": "c-2" });
    assert!(
        client
            .call_tool(call("invoice", forged.clone()))
            .await
            .is_err()
    );
    let mut resumed = call("invoice", json!({ "case": 0 }));
    resumed.request_state = Some("text".into());
    assert!(client.call_tool(resumed).await.is_err());

    let open = client.call_tool(call("open", forged.clone())).await?;
    assert_eq!(open.structured_content, Some(forged));

    let wire = wire.lock().unwrap().join("\n");
    assert!(!wire.contains(SECRET), "{wire}");
    Ok(())
}

#[tokio::test]
async fn guard_layer_refuses_before_the_tool_runs() -> anyhow::Result<()> {
    let mut server = Server::new(Billing);
    server.layer(guard());
    let (client, _) = connect(server, None, modern()).await?;
    // The handler would panic without the injected argument.
    let error = client
        .call_tool(call("invoice", json!({ "case": 0 })))
        .await;
    assert!(matches!(error, Err(ServiceError::McpError(e)) if e.message == "not authorized"));
    Ok(())
}

#[tokio::test]
async fn layer_results_follow_the_negotiated_version() -> anyhow::Result<()> {
    let mut server = Server::new(Billing);
    server.layer(guard());
    let legacy = ClientLifecycleMode::Initialize;
    let (client, wire) = connect(server, Some(Customer("c-1")), legacy.clone()).await?;
    client
        .call_tool(call("invoice", json!({ "case": 0 })))
        .await?;
    let reply = wire.lock().unwrap().last().unwrap().clone();
    assert!(reply.contains(r#""paid":true"#), "{reply}");
    assert!(!reply.contains("resultType"), "{reply}");

    let mut server = Server::new(Billing);
    server.layer(AskForInput);
    let (client, wire) = connect(server, None, legacy).await?;
    assert!(client.call_tool(call("open", json!({}))).await.is_err());
    let reply = wire.lock().unwrap().last().unwrap().clone();
    assert!(!reply.contains("input_required"), "{reply}");
    Ok(())
}
