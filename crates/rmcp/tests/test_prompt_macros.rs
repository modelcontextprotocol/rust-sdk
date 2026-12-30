#![cfg(not(feature = "local"))]
//cargo test --test test_prompt_macros --features "client server"
#![allow(dead_code)]
use std::sync::Arc;

use rmcp::{
    ClientHandler, ErrorData, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::prompt::PromptRouter, wrapper::Parameters},
    model::{
        ClientConfig, ContentBlock, GetPromptRequestParams, GetPromptResponse, GetPromptResult,
        ListPromptsResult, PaginatedRequestParams, Prompt, PromptMessage, Role,
    },
    prompt, prompt_handler, prompt_router,
    service::RequestContext,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, JsonSchema)]
struct CodeReviewRequest {
    file_path: String,
    language: String,
}

#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for Server {}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Server {
    prompt_router: PromptRouter<Self>,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

#[prompt_router]
impl Server {
    pub fn new() -> Self {
        Self {
            prompt_router: Self::prompt_router(),
        }
    }

    /// This prompt is used to review code for best practices.
    #[prompt(
        name = "code-review",
        description = "Review code for best practices and issues."
    )]
    pub async fn code_review(&self, params: Parameters<CodeReviewRequest>) -> Vec<PromptMessage> {
        vec![
            PromptMessage::new_text(
                Role::User,
                format!(
                    "Please review the {} code in: {}",
                    params.0.language, params.0.file_path
                ),
            ),
            PromptMessage::new_text(
                Role::Assistant,
                "I'll review this code for best practices and potential issues.".to_string(),
            ),
        ]
    }

    #[prompt]
    async fn empty_param(&self) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(
            Role::Assistant,
            "This is a prompt with no parameters.".to_string(),
        )]
    }

    #[prompt(description = CONST_PROMPT_DESCRIPTION)]
    async fn const_description_prompt(&self) -> Vec<PromptMessage> {
        vec![]
    }

    #[prompt(description = "A prompt whose fn name is a keyword")]
    async fn r#type(&self) -> Vec<PromptMessage> {
        vec![]
    }
}

#[test]
fn test_raw_identifier_fn_name_is_the_prompt_name() {
    let prompt = Server::type_prompt_attr();
    assert_eq!(prompt.name, "type");

    let router = Server::prompt_router();
    assert!(router.has_route("type"));
    assert!(!router.has_route("r#type"));
}

const CONST_PROMPT_DESCRIPTION: &str = "Prompt description from a const";

// define generic service trait
pub trait DataService: Send + Sync + 'static {
    fn get_context(&self) -> String;
}

// mock service for test
#[derive(Clone)]
struct MockDataService;
impl DataService for MockDataService {
    fn get_context(&self) -> String {
        "mock context data".to_string()
    }
}

// define generic server
#[derive(Debug, Clone)]
pub struct GenericServer<DS: DataService> {
    data_service: Arc<DS>,
    prompt_router: PromptRouter<Self>,
}

#[prompt_router]
impl<DS: DataService> GenericServer<DS> {
    pub fn new(data_service: DS) -> Self {
        Self {
            data_service: Arc::new(data_service),
            prompt_router: Self::prompt_router(),
        }
    }

    #[prompt(description = "Get contextual help from the service")]
    async fn get_help(&self) -> GetPromptResult {
        let context = self.data_service.get_context();
        GetPromptResult::new(vec![
            PromptMessage::new_text(
                Role::User,
                "I need help with the current context.".to_string(),
            ),
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "Based on the context '{}', here's how I can help...",
                    context
                ),
            ),
        ])
        .with_description("Contextual help based on service data")
    }
}

#[prompt_handler]
impl<DS: DataService> ServerHandler for GenericServer<DS> {}

#[tokio::test]
async fn test_prompt_macros() {
    let server = Server::new();
    let _attr = Server::code_review_prompt_attr();
    let _code_review_prompt_attr_fn = Server::code_review_prompt_attr;
    let _code_review_fn = Server::code_review;
    let result = server
        .code_review(Parameters(CodeReviewRequest {
            file_path: "/src/main.rs".into(),
            language: "rust".into(),
        }))
        .await;
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].role, Role::User);
    assert_eq!(result[1].role, Role::Assistant);
}

#[tokio::test]
async fn test_prompt_macros_with_empty_param() {
    let _attr = Server::empty_param_prompt_attr();
    println!("{_attr:?}");
    assert!(
        _attr.arguments.is_none(),
        "Empty param prompt should have no arguments"
    );
}

#[test]
fn test_prompt_description_accepts_const_expr() {
    let prompt = Server::const_description_prompt_prompt_attr();
    assert_eq!(
        prompt.description.as_deref(),
        Some(CONST_PROMPT_DESCRIPTION)
    );
}

#[tokio::test]
async fn test_prompt_macros_with_generics() {
    let mock_service = MockDataService;
    let server = GenericServer::new(mock_service);
    let _attr = GenericServer::<MockDataService>::get_help_prompt_attr();
    let _get_help_call_fn = GenericServer::<MockDataService>::get_help;
    let _get_help_fn = GenericServer::<MockDataService>::get_help;
    let result = server.get_help().await;
    assert!(result.description.is_some());
    assert_eq!(result.messages.len(), 2);
    match &result.messages[1].content {
        ContentBlock::Text(text_content) => {
            assert!(text_content.text.contains("mock context data"));
        }
        _ => panic!("Expected text content"),
    }
}

#[tokio::test]
async fn test_prompt_macros_with_optional_param() {
    let _attr = Server::code_review_prompt_attr();
    let arguments = _attr.arguments.as_ref().unwrap();

    // Check that we have the expected number of arguments
    assert_eq!(arguments.len(), 2);

    // Verify file_path is required
    let file_path_arg = arguments.iter().find(|a| a.name == "file_path").unwrap();
    assert_eq!(file_path_arg.required, Some(true));

    // Verify language is required
    let language_arg = arguments.iter().find(|a| a.name == "language").unwrap();
    assert_eq!(language_arg.required, Some(true));
}

impl CodeReviewRequest {}

// Struct defined for testing optional field schema generation
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
struct OptionalFieldTestSchema {
    #[schemars(description = "An optional description field")]
    description: Option<String>,
}

// Struct defined for testing optional i64 field schema generation and null handling
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
struct OptionalI64TestSchema {
    #[schemars(description = "An optional i64 field")]
    count: Option<i64>,
    mandatory_field: String, // Added to ensure non-empty object schema
}

// Dummy struct to host the test prompt method
#[derive(Debug, Clone)]
pub struct OptionalSchemaTester {
    prompt_router: PromptRouter<Self>,
}

impl Default for OptionalSchemaTester {
    fn default() -> Self {
        Self::new()
    }
}

impl OptionalSchemaTester {
    pub fn new() -> Self {
        Self {
            prompt_router: Self::prompt_router(),
        }
    }
}

#[prompt_router]
impl OptionalSchemaTester {
    // Dummy prompt function using the test schema as an aggregated parameter
    #[prompt(description = "A prompt to test optional schema generation")]
    async fn test_optional(&self, _req: Parameters<OptionalFieldTestSchema>) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(
            Role::Assistant,
            "Testing optional fields".to_string(),
        )]
    }

    // Prompt function to test optional i64 handling
    #[prompt(description = "A prompt to test optional i64 schema generation")]
    async fn test_optional_i64(
        &self,
        Parameters(req): Parameters<OptionalI64TestSchema>,
    ) -> GetPromptResult {
        let message = match req.count {
            Some(c) => format!("Received count: {}", c),
            None => "Received null count".to_string(),
        };

        GetPromptResult::new(vec![PromptMessage::new_text(Role::Assistant, message)])
            .with_description("Test result for optional i64")
    }
}

#[prompt_handler]
// Implement ServerHandler to route prompt calls for OptionalSchemaTester
impl ServerHandler for OptionalSchemaTester {}

#[test]
fn test_optional_field_schema_generation_via_macro() {
    // tests https://github.com/modelcontextprotocol/rust-sdk/issues/135

    // Get the attributes generated by the #[prompt] macro helper
    let prompt_attr = OptionalSchemaTester::test_optional_prompt_attr();

    // Print the actual generated schema for debugging
    println!(
        "Actual arguments generated by macro: {:#?}",
        prompt_attr.arguments
    );

    // Verify the schema generated for the aggregated OptionalFieldTestSchema
    let arguments = prompt_attr.arguments.expect("Should have arguments");

    // Check that we have an argument for the optional description field
    let description_arg = arguments
        .iter()
        .find(|arg| arg.name == "description")
        .expect("Should have description argument");

    // Assert that optional fields are marked as not required
    assert_eq!(
        description_arg.required,
        Some(false),
        "Optional fields should be marked as not required"
    );

    // Check the description is correct
    assert_eq!(
        description_arg.description.as_deref(),
        Some("An optional description field")
    );
}

// Define a dummy client handler
#[derive(Debug, Clone, Default)]
struct DummyClientHandler {}

impl ClientHandler for DummyClientHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::default()
    }
}

#[tokio::test]
async fn test_optional_i64_field_with_null_input() -> anyhow::Result<()> {
    let (server_transport, client_transport) = tokio::io::duplex(4096);

    // Server setup
    let server = OptionalSchemaTester::new();
    let server_handle = tokio::spawn(async move {
        server.serve(server_transport).await?.waiting().await?;
        anyhow::Ok(())
    });

    // Create a simple client handler that just forwards prompt calls
    let client_handler = DummyClientHandler::default();
    let client = client_handler.serve(client_transport).await?;

    // Test null case
    let result = client
        .get_prompt(
            GetPromptRequestParams::new("test_optional_i64").with_arguments(
                serde_json::json!({
                    "count": null,
                    "mandatory_field": "test_null"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    let result_text = match &result.messages.first().unwrap().content {
        ContentBlock::Text(text_content) => text_content.text.as_str(),
        _ => panic!("Expected text content"),
    };

    assert_eq!(
        result_text, "Received null count",
        "Null case should return expected message"
    );

    // Test Some case
    let some_result = client
        .get_prompt(
            GetPromptRequestParams::new("test_optional_i64").with_arguments(
                serde_json::json!({
                    "count": 42,
                    "mandatory_field": "test_some"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    let some_result_text = match &some_result.messages.first().unwrap().content {
        ContentBlock::Text(text_content) => text_content.text.as_str(),
        _ => panic!("Expected text content"),
    };

    assert_eq!(
        some_result_text, "Received count: 42",
        "Some case should return expected message"
    );

    client.cancel().await?;
    server_handle.await??;
    Ok(())
}

/// Regression cover for <https://github.com/modelcontextprotocol/rust-sdk/issues/1092>.
///
/// `#[prompt]` rewrites an `async fn` into `-> Pin<Box<dyn Future<Output = T> + Send + '_>>`
/// exactly as `#[tool]` does, so it carries the same `Send` limitation: a closure taking a
/// reference and returning an `async move` block, buffered by a `futures` combinator, does
/// not compile without boxing the stream first (rust-lang/rust#104382).
#[derive(Debug, Clone)]
struct BufferedStreamPromptServer;

impl BufferedStreamPromptServer {
    /// Fan out over borrowed items, boxing the stream so the closure drops out of the
    /// `Send` computation.
    async fn fan_out_borrowed(&self, items: &[String]) -> Vec<String> {
        use futures::stream::{self, StreamExt};
        stream::iter(items.iter())
            .map(|item| async move { item.to_uppercase() })
            .boxed()
            .buffer_unordered(4)
            .collect()
            .await
    }
}

#[prompt_router]
impl BufferedStreamPromptServer {
    /// Build a message from a fixed list run through a boxed, buffered stream.
    #[prompt(name = "buffered_stream", description = "Fan out over borrowed items")]
    async fn buffered_stream(&self) -> Vec<PromptMessage> {
        let items = vec!["a".to_string(), "b".to_string()];
        let mut out = self.fan_out_borrowed(&items).await;
        out.sort();
        vec![PromptMessage::new_text(Role::User, out.join(","))]
    }
}

#[prompt_handler]
impl ServerHandler for BufferedStreamPromptServer {}

#[tokio::test]
async fn test_async_prompt_with_buffered_stream() {
    let server = BufferedStreamPromptServer;
    let messages = server.buffered_stream().await;
    match &messages.first().unwrap().content {
        ContentBlock::Text(text) => assert_eq!(text.text, "A,B"),
        _ => panic!("Expected text content"),
    }

    let router = BufferedStreamPromptServer::prompt_router();
    assert!(router.has_route("buffered_stream"));
}

#[derive(Debug, Clone)]
struct HandWrittenListServer;

#[prompt_router]
impl HandWrittenListServer {
    #[prompt(name = "routed", description = "Served by the router")]
    async fn routed(&self) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(Role::User, "from the router")]
    }
}

#[prompt_handler]
impl ServerHandler for HandWrittenListServer {
    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
            "listed_by_hand",
            None::<String>,
            None,
        )]))
    }
}

#[derive(Debug, Clone)]
struct HandWrittenGetServer;

#[prompt_router]
impl HandWrittenGetServer {
    #[prompt(name = "routed", description = "Served by the router")]
    async fn routed(&self) -> Vec<PromptMessage> {
        vec![PromptMessage::new_text(Role::User, "from the router")]
    }
}

#[prompt_handler]
impl ServerHandler for HandWrittenGetServer {
    async fn get_prompt(
        &self,
        _request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            "from the hand-written get_prompt",
        )])
        .into())
    }
}

fn message_text(result: &GetPromptResult) -> &str {
    match &result.messages.first().expect("one message").content {
        ContentBlock::Text(text) => &text.text,
        other => panic!("expected text content, got {other:?}"),
    }
}

#[tokio::test]
async fn test_prompt_handler_keeps_hand_written_list_prompts() -> anyhow::Result<()> {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle = tokio::spawn(async move {
        HandWrittenListServer
            .serve(server_transport)
            .await?
            .waiting()
            .await?;
        anyhow::Ok(())
    });
    let client = DummyClientHandler::default()
        .serve(client_transport)
        .await?;

    let prompts = client.list_all_prompts().await?;
    let names: Vec<_> = prompts.iter().map(|prompt| prompt.name.as_str()).collect();
    assert_eq!(names, ["listed_by_hand"]);

    let result = client
        .get_prompt(GetPromptRequestParams::new("routed"))
        .await?;
    assert_eq!(message_text(&result), "from the router");

    client.cancel().await?;
    server_handle.await??;
    Ok(())
}

#[tokio::test]
async fn test_prompt_handler_keeps_hand_written_get_prompt() -> anyhow::Result<()> {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let server_handle = tokio::spawn(async move {
        HandWrittenGetServer
            .serve(server_transport)
            .await?
            .waiting()
            .await?;
        anyhow::Ok(())
    });
    let client = DummyClientHandler::default()
        .serve(client_transport)
        .await?;

    let result = client
        .get_prompt(GetPromptRequestParams::new("routed"))
        .await?;
    assert_eq!(message_text(&result), "from the hand-written get_prompt");

    let prompts = client.list_all_prompts().await?;
    let names: Vec<_> = prompts.iter().map(|prompt| prompt.name.as_str()).collect();
    assert_eq!(names, ["routed"]);

    client.cancel().await?;
    server_handle.await??;
    Ok(())
}

struct DocCommentPromptServer;

#[prompt_router]
impl DocCommentPromptServer {
    /// Review a change.
    ///
    /// Example:
    ///
    /// ```python
    /// for f in files:
    ///     print(f)
    /// ```
    ///
    /// Checklist:
    ///
    /// - correctness
    ///   - edge cases
    /// - style
    #[prompt]
    async fn review(&self) -> Vec<PromptMessage> {
        vec![]
    }

    /**
        Block prompt description.

            indented example
    */
    #[prompt]
    async fn block_doc(&self) -> Vec<PromptMessage> {
        vec![]
    }

    #[allow(clippy::empty_docs)]
    ///
    ///
    #[prompt]
    async fn blank_only_doc(&self) -> Vec<PromptMessage> {
        vec![]
    }

    /// Header.
    ///
    #[doc = concat!("macro ", "body")]
    ///
    /// Footer.
    #[prompt]
    async fn macro_mixed_doc(&self) -> Vec<PromptMessage> {
        vec![]
    }

    /// First paragraph.
    ///
    ///     indented
    #[prompt(description = "Explicit prompt override")]
    async fn explicit_override(&self) -> Vec<PromptMessage> {
        vec![]
    }
}

#[test]
fn test_prompt_doc_comments_preserve_blank_lines_and_indentation() {
    assert_eq!(
        DocCommentPromptServer::review_prompt_attr()
            .description
            .as_deref(),
        Some(
            "Review a change.\n\nExample:\n\n```python\nfor f in files:\n    print(f)\n```\n\nChecklist:\n\n- correctness\n  - edge cases\n- style"
        )
    );
    assert_eq!(
        DocCommentPromptServer::block_doc_prompt_attr()
            .description
            .as_deref(),
        Some("Block prompt description.\n\n    indented example")
    );
    assert_eq!(
        DocCommentPromptServer::blank_only_doc_prompt_attr().description,
        None
    );
    assert_eq!(
        DocCommentPromptServer::macro_mixed_doc_prompt_attr()
            .description
            .as_deref(),
        Some("Header.\n\nmacro body\n\nFooter.")
    );
    assert_eq!(
        DocCommentPromptServer::explicit_override_prompt_attr()
            .description
            .as_deref(),
        Some("Explicit prompt override")
    );
}
