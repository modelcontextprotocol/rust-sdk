// cargo test --test test_tool_guard --features "client server macros"
#![cfg(all(feature = "client", feature = "server", not(feature = "local")))]

use rmcp::{
    ErrorData, RoleClient, RoleServer, ServerHandler, ServiceExt,
    handler::server::{
        router::tool::{ToolGuard, ToolGuardError, ToolRouter},
        tool::ToolCallContext,
        wrapper::{Json, Parameters},
    },
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ListToolsResult,
        PaginatedRequestParams, Tool,
    },
    schemars::{self, JsonSchema},
    service::{RequestContext, RunningService},
    tool, tool_router,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const SECRET: &str = "secret detail";

#[derive(Clone)]
struct Customer(String);

#[derive(Clone)]
struct Billing {
    customer: Option<Customer>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, JsonSchema)]
struct InvoiceArgs {
    customer_id: String,
    number: u32,
}

#[derive(Serialize, JsonSchema)]
struct HiddenAddress {
    street: String,
}

#[derive(Serialize, JsonSchema)]
struct Amount {
    cents: u32,
}

#[derive(Serialize, JsonSchema)]
struct Invoice {
    customer: String,
    amount: Amount,
    address: HiddenAddress,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
enum Reason {
    Late,
    Lost,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct ClosedArgs {
    count: Option<u32>,
    reasons: Vec<Reason>,
    nested: Nested,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Nested {
    urgent: bool,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct TextArgs {
    count: u32,
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct NestedTextArgs {
    items: Vec<TextArgs>,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct AnyArgs {
    any: Value,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "kind")]
#[allow(dead_code)]
enum Kind {
    A { count: u32 },
    B,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct Labelled {
    label: String,
    #[serde(flatten)]
    kind: Kind,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct TextBesideVariantsArgs {
    item: Labelled,
}

#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
struct ExtraArgs {
    count: u32,
    #[serde(flatten)]
    extra: std::collections::HashMap<String, Value>,
}

#[tool_router]
impl Billing {
    #[tool(description = "Look up an invoice")]
    fn invoice(&self, Parameters(args): Parameters<InvoiceArgs>) -> Json<Invoice> {
        Json(Invoice {
            customer: args.customer_id,
            amount: Amount { cents: args.number },
            address: HiddenAddress {
                street: SECRET.into(),
            },
        })
    }

    #[tool(description = "Answers in plain text")]
    fn plain_text(&self) -> String {
        SECRET.into()
    }

    #[tool(description = "Fails with a tool error")]
    fn tool_error(&self) -> Result<String, String> {
        Err(SECRET.into())
    }

    #[tool(description = "Fails with structured content")]
    fn structured_error(&self) -> CallToolResult {
        CallToolResult::structured_error(json!({ "customer": SECRET }))
    }

    #[tool(description = "Fails with a protocol error")]
    fn protocol_error(&self) -> Result<String, ErrorData> {
        Err(ErrorData::internal_error(SECRET, Some(json!(SECRET))))
    }

    #[tool(description = "Closed arguments")]
    fn closed(&self, Parameters(_): Parameters<ClosedArgs>) -> String {
        String::new()
    }

    #[tool(description = "An optional text argument")]
    fn text(&self, Parameters(_): Parameters<TextArgs>) -> String {
        String::new()
    }

    #[tool(description = "Text inside an array of objects")]
    fn nested_text(&self, Parameters(_): Parameters<NestedTextArgs>) -> String {
        String::new()
    }

    #[tool(description = "Any JSON value")]
    fn any(&self, Parameters(_): Parameters<AnyArgs>) -> String {
        String::new()
    }

    #[tool(description = "Text next to a flattened enum")]
    fn text_beside_variants(&self, Parameters(_): Parameters<TextBesideVariantsArgs>) -> String {
        String::new()
    }

    #[tool(description = "Undeclared arguments")]
    fn extra(&self, Parameters(_): Parameters<ExtraArgs>) -> String {
        String::new()
    }
}

impl ServerHandler for Billing {
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tool_router.list_all()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        // Stands in for an authentication layer.
        if let Some(customer) = &self.customer {
            context.extensions.insert(customer.clone());
        }
        self.tool_router
            .call(ToolCallContext::new(self, request, context))
            .await
    }
}

fn invoice_guard() -> ToolGuard {
    ToolGuard::new()
        .inject("customer_id", |request| {
            request.get::<Customer>().map(|customer| customer.0.clone())
        })
        .expose(["customer", "amount"])
        .closed_input()
}

fn guard(tool: &str, guard: ToolGuard) -> Result<ToolRouter<Billing>, ToolGuardError> {
    Billing::tool_router().with_guard(tool, guard)
}

async fn connect(
    customer: Option<&str>,
    tool_router: ToolRouter<Billing>,
) -> anyhow::Result<RunningService<RoleClient, ()>> {
    let server = Billing {
        customer: customer.map(|id| Customer(id.into())),
        tool_router,
    };
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        server
            .serve(server_transport)
            .await?
            .waiting()
            .await
            .map_err(anyhow::Error::from)
    });
    Ok(().serve(client_transport).await?)
}

fn call(tool: &'static str, arguments: Value) -> CallToolRequestParams {
    CallToolRequestParams::new(tool).with_arguments(arguments.as_object().unwrap().clone())
}

#[tokio::test]
async fn guarded_tool_shows_and_returns_only_what_the_guard_names() -> anyhow::Result<()> {
    let client = connect(Some("c-1"), guard("invoice", invoice_guard())?).await?;

    let tools = client.list_all_tools().await?;
    let tool: &Tool = tools.iter().find(|tool| tool.name == "invoice").unwrap();
    let input = Value::Object((*tool.input_schema).clone());
    assert!(input["properties"].get("number").is_some());
    assert_eq!(input["required"], json!(["number"]));
    let listed = serde_json::to_string(tool)?;
    assert!(listed.contains("cents"), "{listed}");
    for hidden in ["customer_id", "address", "HiddenAddress", "street"] {
        assert!(!listed.contains(hidden), "{hidden} in {listed}");
    }

    let result = client
        .call_tool(call("invoice", json!({"number": 7})))
        .await?;
    assert_eq!(
        result.structured_content,
        Some(json!({"customer": "c-1", "amount": {"cents": 7}}))
    );
    assert!(!serde_json::to_string(&result)?.contains(SECRET));
    Ok(())
}

#[tokio::test]
async fn injected_argument_cannot_be_set_or_missing() -> anyhow::Result<()> {
    let client = connect(Some("c-1"), guard("invoice", invoice_guard())?).await?;
    let set = json!({"number": 7, "customer_id": "c-2"});
    assert!(client.call_tool(call("invoice", set)).await.is_err());
    let undeclared = json!({"number": 7, "note": "text"});
    assert!(client.call_tool(call("invoice", undeclared)).await.is_err());

    let anonymous = connect(None, guard("invoice", invoice_guard())?).await?;
    let call = call("invoice", json!({"number": 7}));
    assert!(anonymous.call_tool(call).await.is_err());
    Ok(())
}

#[tokio::test]
async fn every_authorize_check_must_pass() -> anyhow::Result<()> {
    for (first, second) in [(true, true), (true, false), (false, true)] {
        let guard = invoice_guard()
            .authorize(move |_| first)
            .authorize(move |_| second);
        let client = connect(
            Some("c-1"),
            Billing::tool_router().with_guard("invoice", guard)?,
        )
        .await?;
        let result = client
            .call_tool(call("invoice", json!({"number": 7})))
            .await;
        assert_eq!(result.is_ok(), first && second);
    }
    Ok(())
}

#[tokio::test]
async fn unfiltered_results_and_errors_become_a_generic_error() -> anyhow::Result<()> {
    for tool in [
        "plain_text",
        "tool_error",
        "structured_error",
        "protocol_error",
    ] {
        let guard = ToolGuard::new().expose(["customer"]);
        let client = connect(None, Billing::tool_router().with_guard(tool, guard)?).await?;
        let result = client.call_tool(call(tool, json!({}))).await?;
        assert_eq!(result.is_error, Some(true), "{tool}");
        assert!(!serde_json::to_string(&result)?.contains(SECRET), "{tool}");
    }
    Ok(())
}

#[tokio::test]
async fn nothing_is_exposed_by_default() -> anyhow::Result<()> {
    let router = guard("invoice", ToolGuard::new())?;
    let client = connect(None, router).await?;
    let arguments = json!({"customer_id": "c-1", "number": 7});
    let result = client.call_tool(call("invoice", arguments)).await?;
    assert_eq!(result.structured_content, Some(json!({})));
    Ok(())
}

#[test]
fn closed_input_accepts_only_arguments_without_text() {
    let open = |tool: &str| match guard(tool, ToolGuard::new().closed_input()) {
        Ok(_) => None,
        Err(ToolGuardError::OpenInput { argument, .. }) => Some(argument),
        Err(error) => panic!("{error}"),
    };
    assert_eq!(open("closed"), None);
    assert_eq!(open("plain_text"), None);
    assert_eq!(open("text"), Some(Some("note".into())));
    assert_eq!(open("nested_text"), Some(Some("items".into())));
    assert_eq!(open("any"), Some(Some("any".into())));
    assert_eq!(open("text_beside_variants"), Some(Some("item".into())));
    assert_eq!(open("extra"), Some(None));
}

#[test]
fn guard_that_does_not_fit_the_tool_is_an_error() {
    let message = |tool, contract| guard(tool, contract).unwrap_err().to_string();
    assert_eq!(message("nope", ToolGuard::new()), "no tool named `nope`");
    assert_eq!(
        message("invoice", ToolGuard::new().inject("client", |_| Some(1))),
        "tool `invoice` has no argument `client`"
    );
    assert_eq!(
        message("invoice", ToolGuard::new().expose(["missing"])),
        "tool `invoice` has no result field `missing`"
    );
    assert_eq!(
        message("text", ToolGuard::new().closed_input()),
        "tool `text` accepts arbitrary text in argument `note`"
    );
}
