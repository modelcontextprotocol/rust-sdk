#![cfg(not(feature = "local"))]
#![cfg(all(feature = "client", feature = "server"))]

use std::sync::Arc;

use rmcp::{
    ErrorData as McpError, RoleClient, RoleServer, ServerHandler, Service, ServiceError,
    ServiceExt,
    handler::server::{
        prompt::IntoGetPromptResult,
        router::{Router, prompt::PromptRoute, tool::ToolRoute},
    },
    model::{
        CallToolResult, ErrorCode, GetPromptRequestParams, GetPromptResponse, GetPromptResult,
        ListPromptsResult, ListToolsResult, PaginatedRequestParams, Prompt, PromptMessage, Role,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::{RequestContext, RunningService},
};

struct PromptHandler(Vec<Prompt>);
impl ServerHandler for PromptHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_prompts().build())
    }
    async fn list_prompts(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        Ok(ListPromptsResult {
            prompts: self.0.clone(),
            ..Default::default()
        })
    }
    async fn get_prompt(
        &self,
        req: GetPromptRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        GetPromptResult::new(vec![PromptMessage::new_text(
            Role::Assistant,
            format!("from handler: {}", req.name),
        )])
        .into_get_prompt_result()
    }
}

struct PaginatedPromptHandler;
impl ServerHandler for PaginatedPromptHandler {
    fn get_info(&self) -> ServerConfig {
        ServerHandler::get_info(&DefaultDeclared)
    }
    async fn list_tools(
        &self,
        req: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        NonPaginatedToolHandler.list_tools(req, ctx).await
    }
    async fn list_prompts(
        &self,
        req: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        match req.and_then(|p| p.cursor) {
            None => Ok(ListPromptsResult {
                prompts: vec![mk_prompt("page-1", "h")],
                next_cursor: Some("page-2".into()),
                ..Default::default()
            }),
            Some(c) if c == "page-2" => Ok(ListPromptsResult {
                prompts: vec![mk_prompt("shared", "h"), mk_prompt("page-2", "h")],
                ..Default::default()
            }),
            Some(_) => Err(McpError::invalid_params("unknown cursor", None)),
        }
    }
}

struct PaginatedToolHandler;
impl ServerHandler for PaginatedToolHandler {
    fn get_info(&self) -> ServerConfig {
        ServerHandler::get_info(&DefaultDeclared)
    }
    async fn list_prompts(
        &self,
        req: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        NonPaginatedPromptHandler.list_prompts(req, ctx).await
    }
    async fn list_tools(
        &self,
        req: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        match req.and_then(|p| p.cursor) {
            None => Ok(ListToolsResult {
                tools: vec![mk_tool("page-1", "h")],
                next_cursor: Some("page-2".into()),
                ..Default::default()
            }),
            Some(c) if c == "page-2" => Ok(ListToolsResult {
                tools: vec![mk_tool("shared", "h"), mk_tool("page-2", "h")],
                ..Default::default()
            }),
            Some(_) => Err(McpError::invalid_params("unknown cursor", None)),
        }
    }
}

struct DefaultDeclared;
impl ServerHandler for DefaultDeclared {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_prompts()
                .enable_tools()
                .build(),
        )
    }
}

struct NonPaginatedPromptHandler;
impl ServerHandler for NonPaginatedPromptHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_prompts().build())
    }
    async fn list_prompts(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        Ok(ListPromptsResult {
            prompts: vec![mk_prompt("handler-prompt", "h")],
            next_cursor: None,
            ..Default::default()
        })
    }
}

struct NonPaginatedToolHandler;
impl ServerHandler for NonPaginatedToolHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: vec![mk_tool("handler-tool", "h")],
            next_cursor: None,
            ..Default::default()
        })
    }
}

fn mk_prompt(name: &str, desc: &str) -> Prompt {
    serde_json::from_value(serde_json::json!({ "name": name, "description": desc }))
        .expect("prompt")
}
fn mk_tool(name: &str, desc: &str) -> Tool {
    Tool::new(
        name.to_owned(),
        desc.to_owned(),
        Arc::new(Default::default()),
    )
}
fn mk_tool_route<S: Send + Sync + 'static>(name: &str, desc: &str) -> ToolRoute<S> {
    ToolRoute::new_dyn(mk_tool(name, desc), |_| {
        Box::pin(async { Ok(CallToolResult::default().into()) })
    })
}
fn mk_route<S: Send + Sync + 'static>(
    name: &str,
    desc: &str,
    text: &'static str,
) -> PromptRoute<S> {
    PromptRoute::new_dyn(mk_prompt(name, desc), move |_| {
        Box::pin(async move {
            GetPromptResult::new(vec![PromptMessage::new_text(Role::Assistant, text)])
                .into_get_prompt_result()
        })
    })
}
async fn connect<S: Service<RoleServer>>(server: S) -> RunningService<RoleClient, ()> {
    let (st, ct) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let _ = server.serve(st).await.unwrap().waiting().await;
    });
    ().serve(ct).await.unwrap()
}
fn bad_cursor() -> Option<PaginatedRequestParams> {
    Some(PaginatedRequestParams::default().with_cursor(Some("unissued".into())))
}
fn err_code<T: std::fmt::Debug>(r: Result<T, ServiceError>) -> ErrorCode {
    match r {
        Err(ServiceError::McpError(e)) => e.code,
        other => panic!("expected error, got {other:?}"),
    }
}

#[tokio::test]
async fn router_lists_wrapped_handler_prompts_after_routed_and_dedupes() {
    let r = Router::new(PromptHandler(vec![
        mk_prompt("shared", "h"),
        mk_prompt("handler-prompt", "h"),
    ]))
    .with_prompt(mk_route("routed", "r", "r"))
    .with_prompt(mk_route("shared", "r", "rs"));
    let c = connect(r).await;
    let listed = c.list_prompts(None).await.expect("list");
    let names: Vec<_> = listed.prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["routed", "shared", "handler-prompt"]);
    assert_eq!(listed.prompts[1].description.as_deref(), Some("r"));
    let got = c
        .get_prompt(
            serde_json::from_value(serde_json::json!({ "name": "handler-prompt" })).unwrap(),
        )
        .await
        .expect("get");
    assert!(
        serde_json::to_value(&got)
            .unwrap()
            .to_string()
            .contains("from handler: handler-prompt")
    );
}

#[tokio::test]
async fn router_preserves_handler_prompt_pagination_without_repeating_routed() {
    let r = Router::new(PaginatedPromptHandler)
        .with_prompt(mk_route("routed", "r", "r"))
        .with_prompt(mk_route("shared", "r", "rs"));
    let c = connect(r).await;
    let p1 = c.list_prompts(None).await.expect("page 1");
    assert_eq!(
        p1.prompts
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["routed", "shared", "page-1"]
    );
    assert_eq!(p1.next_cursor.as_deref(), Some("page-2"));
    let p2 = c
        .list_prompts(Some(
            PaginatedRequestParams::default().with_cursor(p1.next_cursor),
        ))
        .await
        .expect("page 2");
    assert_eq!(
        p2.prompts
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["page-2"]
    );
    assert_eq!(p2.next_cursor, None);
}

#[tokio::test]
async fn router_preserves_handler_tool_pagination_without_repeating_routed() {
    let mut r = Router::new(PaginatedToolHandler)
        .with_tool(mk_tool_route("routed", "r"))
        .with_tool(mk_tool_route("shared", "r"));
    r.tool_router.transparent_when_not_found = true;
    let c = connect(r).await;
    let p1 = c.list_tools(None).await.expect("page 1");
    assert_eq!(
        p1.tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>(),
        vec!["routed", "shared", "page-1"]
    );
    assert_eq!(p1.tools[1].description.as_deref(), Some("r"));
    assert_eq!(p1.next_cursor.as_deref(), Some("page-2"));
    let p2 = c
        .list_tools(Some(
            PaginatedRequestParams::default().with_cursor(p1.next_cursor),
        ))
        .await
        .expect("page 2");
    assert_eq!(
        p2.tools.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>(),
        vec!["page-2"]
    );
    assert_eq!(p2.next_cursor, None);
}

#[tokio::test]
async fn default_handler_and_router_reject_unissued_cursor() {
    let c = connect(Router::new(DefaultDeclared)).await;
    assert_eq!(
        err_code(c.list_prompts(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
    let c2 = connect(DefaultDeclared).await;
    assert_eq!(
        err_code(c2.list_prompts(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
    assert_eq!(
        err_code(c2.list_tools(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
}

#[tokio::test]
async fn router_rejects_unissued_cursor_on_non_paginating_handler_prompts() {
    let r = Router::new(NonPaginatedPromptHandler).with_prompt(mk_route("routed", "r", "r"));
    let c = connect(r).await;
    assert_eq!(
        err_code(c.list_prompts(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
}

#[tokio::test]
async fn router_rejects_unissued_cursor_on_non_paginating_handler_tools() {
    let mut r = Router::new(NonPaginatedToolHandler).with_tool(mk_tool_route("routed", "r"));
    r.tool_router.transparent_when_not_found = true;
    let c = connect(r).await;
    assert_eq!(
        err_code(c.list_tools(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
}

#[tokio::test]
async fn router_rejects_unissued_prompt_cursor_after_tool_pagination() {
    let mut r = Router::new(PaginatedToolHandler).with_prompt(mk_route("routed", "r", "r"));
    r.tool_router.transparent_when_not_found = true;
    let c = connect(r).await;
    assert!(c.list_tools(None).await.unwrap().next_cursor.is_some());
    assert_eq!(
        err_code(c.list_prompts(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
}

#[tokio::test]
async fn router_rejects_unissued_tool_cursor_after_prompt_pagination() {
    let mut r = Router::new(PaginatedPromptHandler).with_tool(mk_tool_route("routed", "r"));
    r.tool_router.transparent_when_not_found = true;
    let c = connect(r).await;
    assert!(c.list_prompts(None).await.unwrap().next_cursor.is_some());
    assert_eq!(
        err_code(c.list_tools(bad_cursor()).await),
        ErrorCode::INVALID_PARAMS
    );
}

#[tokio::test]
async fn router_accepts_handler_cursor_on_paginating_handler_prompts() {
    let r = Router::new(PaginatedPromptHandler).with_prompt(mk_route("routed", "r", "r"));
    let c = connect(r).await;
    let p1 = c.list_prompts(None).await.expect("page 1");
    let cursor = p1.next_cursor.expect("page-1 should issue a cursor");
    let p2 = c
        .list_prompts(Some(
            PaginatedRequestParams::default().with_cursor(Some(cursor)),
        ))
        .await
        .expect("page 2");
    assert_eq!(p2.next_cursor, None);
}

#[tokio::test]
async fn router_accepts_handler_cursor_on_paginating_handler_tools() {
    let mut r = Router::new(PaginatedToolHandler).with_tool(mk_tool_route("routed", "r"));
    r.tool_router.transparent_when_not_found = true;
    let c = connect(r).await;
    let p1 = c.list_tools(None).await.expect("page 1");
    let cursor = p1.next_cursor.expect("page-1 should issue a cursor");
    let p2 = c
        .list_tools(Some(
            PaginatedRequestParams::default().with_cursor(Some(cursor)),
        ))
        .await
        .expect("page 2");
    assert_eq!(p2.next_cursor, None);
}
