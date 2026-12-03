#![cfg(not(feature = "local"))]

use std::sync::{Arc, Mutex};

use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock},
    service::RequestContext,
};
use tracing_subscriber::layer::SubscriberExt;

const ARGUMENT: &str = "argument-41001";
const RESULT: &str = "result-42002";

struct Server;

impl ServerHandler for Server {
    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        Ok(CallToolResult::success(vec![ContentBlock::text(RESULT)]).into())
    }
}

struct CapturingLayer {
    events: Arc<Mutex<Vec<(tracing::Level, String)>>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturingLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = FieldVisitor(String::new());
        event.record(&mut visitor);
        self.events
            .lock()
            .unwrap()
            .push((*event.metadata().level(), visitor.0));
    }
}

struct FieldVisitor(String);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }
}

#[tokio::test(flavor = "current_thread")]
async fn tool_call_payloads_are_logged_only_at_trace() -> anyhow::Result<()> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(CapturingLayer {
        events: events.clone(),
    });
    let _guard = tracing::subscriber::set_default(subscriber);

    let (server_transport, client_transport) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let server = Server.serve(server_transport).await?;
        server.waiting().await?;
        anyhow::Ok(())
    });
    let client = ().serve(client_transport).await?;
    let arguments = serde_json::json!({ "secret": ARGUMENT });
    client
        .call_tool(
            CallToolRequestParams::new("echo")
                .with_arguments(arguments.as_object().unwrap().clone()),
        )
        .await?;
    client.cancel().await?;

    let events = events.lock().unwrap();
    let (trace, above_trace): (Vec<_>, Vec<_>) = events
        .iter()
        .partition(|(level, _)| *level == tracing::Level::TRACE);

    for (level, fields) in &above_trace {
        assert!(
            !fields.contains(ARGUMENT) && !fields.contains(RESULT),
            "{level} event logs a tool call payload: {fields}"
        );
    }
    assert!(
        above_trace
            .iter()
            .any(|(level, fields)| *level == tracing::Level::DEBUG
                && fields.contains("received request")
                && fields.contains("tools/call")),
        "debug should still log the request method"
    );
    assert!(trace.iter().any(|(_, fields)| fields.contains(ARGUMENT)));
    assert!(trace.iter().any(|(_, fields)| fields.contains(RESULT)));
    Ok(())
}
