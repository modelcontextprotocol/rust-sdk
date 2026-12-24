//cargo test --test test_prompt_handler --features "client server"
// Tests for verifying that the #[prompt_handler] macro correctly generates
// the ServerHandler trait implementation methods.
#![allow(dead_code)]

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    handler::server::router::{prompt::PromptRouter, tool::ToolRouter},
    model::{ListPromptsResult, PaginatedRequestParams},
    prompt_handler,
    service::RequestContext,
    tool_handler,
};

#[derive(Debug, Clone)]
pub struct TestPromptServer {
    prompt_router: PromptRouter<Self>,
}

impl Default for TestPromptServer {
    fn default() -> Self {
        Self::new()
    }
}

impl TestPromptServer {
    pub fn new() -> Self {
        Self {
            prompt_router: PromptRouter::new(),
        }
    }
}

#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for TestPromptServer {}

#[derive(Debug, Clone)]
pub struct CustomRouterServer {
    custom_router: PromptRouter<Self>,
}

impl Default for CustomRouterServer {
    fn default() -> Self {
        Self::new()
    }
}

impl CustomRouterServer {
    pub fn new() -> Self {
        Self {
            custom_router: PromptRouter::new(),
        }
    }

    pub fn get_custom_router(&self) -> &PromptRouter<Self> {
        &self.custom_router
    }
}

#[prompt_handler(router = self.custom_router)]
impl ServerHandler for CustomRouterServer {}

#[derive(Debug, Clone)]
pub struct GenericPromptServer<T: Send + Sync + 'static> {
    prompt_router: PromptRouter<Self>,
    _marker: std::marker::PhantomData<T>,
}

impl<T: Send + Sync + 'static> Default for GenericPromptServer<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Send + Sync + 'static> GenericPromptServer<T> {
    pub fn new() -> Self {
        Self {
            prompt_router: PromptRouter::new(),
            _marker: std::marker::PhantomData,
        }
    }
}

#[prompt_handler(router = self.prompt_router)]
impl<T: Send + Sync + 'static> ServerHandler for GenericPromptServer<T> {}

#[test]
fn test_prompt_handler_basic() {
    let server = TestPromptServer::new();

    // Test that the server implements ServerHandler
    fn assert_server_handler<T: ServerHandler>(_: &T) {}
    assert_server_handler(&server);

    // Test that the prompt router is accessible
    assert_eq!(server.prompt_router.list_all().len(), 0);
}

#[test]
fn test_prompt_handler_custom_router() {
    let server = CustomRouterServer::new();

    // Test that the server implements ServerHandler
    fn assert_server_handler<T: ServerHandler>(_: &T) {}
    assert_server_handler(&server);

    // Test that the custom router is used
    assert_eq!(server.custom_router.list_all().len(), 0);
}

#[test]
fn test_prompt_handler_with_generics() {
    let server = GenericPromptServer::<String>::new();

    // Test that generic server implements ServerHandler
    fn assert_server_handler<T: ServerHandler>(_: &T) {}
    assert_server_handler(&server);

    // Test with a different generic type
    let server2 = GenericPromptServer::<i32>::new();
    assert_server_handler(&server2);
}

#[test]
fn test_prompt_handler_trait_implementation() {
    // This test verifies that the prompt_handler macro generates proper ServerHandler implementation
    // The actual method signatures are tested through the ServerHandler trait bound
    fn compile_time_check<T: ServerHandler>() {}

    compile_time_check::<TestPromptServer>();
    compile_time_check::<CustomRouterServer>();
    compile_time_check::<GenericPromptServer<String>>();
}

// Test that the macro works with different server configurations
mod nested {
    use super::*;

    #[derive(Debug, Clone)]
    pub struct NestedServer {
        prompt_router: PromptRouter<Self>,
    }

    impl NestedServer {
        pub fn new() -> Self {
            Self {
                prompt_router: PromptRouter::new(),
            }
        }
    }

    #[prompt_handler(router = self.prompt_router)]
    impl ServerHandler for NestedServer {}

    #[test]
    fn test_nested_prompt_handler() {
        let server = NestedServer::new();
        // Verify it implements ServerHandler
        fn assert_server_handler<T: ServerHandler>(_: &T) {}
        assert_server_handler(&server);
    }
}

#[test]
fn prompt_handler_should_default_server_name_to_the_callers_crate() {
    let info = TestPromptServer::new().get_info();

    assert_eq!(info.server_info.name, env!("CARGO_CRATE_NAME"));
}

#[derive(Debug, Clone)]
pub struct ToolHandlerAbove {
    tool_router: ToolRouter<Self>,
    prompt_router: PromptRouter<Self>,
}

#[tool_handler(router = self.tool_router)]
#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for ToolHandlerAbove {}

#[derive(Debug, Clone)]
pub struct PromptHandlerAbove {
    tool_router: ToolRouter<Self>,
    prompt_router: PromptRouter<Self>,
}

#[prompt_handler(router = self.prompt_router)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for PromptHandlerAbove {}

#[test]
fn stacked_handlers_should_advertise_tools_and_prompts_in_either_order() {
    let tool_handler_above = ToolHandlerAbove {
        tool_router: ToolRouter::new(),
        prompt_router: PromptRouter::new(),
    }
    .get_info()
    .capabilities;
    let prompt_handler_above = PromptHandlerAbove {
        tool_router: ToolRouter::new(),
        prompt_router: PromptRouter::new(),
    }
    .get_info()
    .capabilities;

    for capabilities in [tool_handler_above, prompt_handler_above] {
        assert!(capabilities.tools.is_some(), "{capabilities:?}");
        assert!(capabilities.prompts.is_some(), "{capabilities:?}");
    }
}

#[derive(Debug, Clone)]
pub struct ListPromptsOnly {
    tool_router: ToolRouter<Self>,
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ListPromptsOnly {
    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult::default())
    }
}

#[test]
fn tool_handler_should_not_advertise_prompts_without_get_prompt() {
    let capabilities = ListPromptsOnly {
        tool_router: ToolRouter::new(),
    }
    .get_info()
    .capabilities;

    assert!(capabilities.tools.is_some(), "{capabilities:?}");
    assert!(capabilities.prompts.is_none(), "{capabilities:?}");
}

#[derive(Debug, Clone)]
pub struct CfgDisabledPrompts {
    tool_router: ToolRouter<Self>,
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CfgDisabledPrompts {
    #[cfg(not(test))]
    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult::default())
    }

    #[cfg(not(test))]
    async fn get_prompt(
        &self,
        _request: rmcp::model::GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, ErrorData> {
        unreachable!()
    }
}

#[test]
fn tool_handler_should_not_advertise_prompts_disabled_by_cfg() {
    let capabilities = CfgDisabledPrompts {
        tool_router: ToolRouter::new(),
    }
    .get_info()
    .capabilities;

    assert!(capabilities.tools.is_some(), "{capabilities:?}");
    assert!(capabilities.prompts.is_none(), "{capabilities:?}");
}
