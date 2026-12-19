use rmcp::{ServerHandler, model::GetPromptResult, prompt, prompt_router, tool, tool_router};

struct ConditionalRoutes;

impl ServerHandler for ConditionalRoutes {}

#[tool_router]
impl ConditionalRoutes {
    #[tool]
    async fn always_tool(&self) {}

    #[cfg(any())]
    #[tool]
    async fn disabled_tool(&self) {}

    #[cfg(test)]
    #[tool]
    async fn enabled_tool(&self) {}

    #[cfg_attr(test, cfg_attr(test, cfg(any())))]
    #[tool]
    async fn nested_disabled_tool(&self) {}

    #[cfg_attr(test, cfg(test), inline)]
    #[tool]
    async fn inline_tool(&self) {}
}

#[prompt_router]
impl ConditionalRoutes {
    #[prompt]
    async fn always_prompt(&self) -> GetPromptResult {
        GetPromptResult::default()
    }

    #[prompt]
    #[cfg(any())]
    async fn disabled_prompt(&self) -> GetPromptResult {
        GetPromptResult::default()
    }

    #[cfg(test)]
    #[cfg_attr(any(), cfg(any()))]
    #[prompt]
    async fn enabled_prompt(&self) -> GetPromptResult {
        GetPromptResult::default()
    }

    #[cfg_attr(test, cfg(any()))]
    #[prompt]
    async fn disabled_by_cfg_attr(&self) -> GetPromptResult {
        GetPromptResult::default()
    }
}

#[tool_router(router = disabled_tool_router)]
impl ConditionalRoutes {
    #[cfg(any())]
    #[tool]
    async fn only_disabled_tool(&self) {}
}

#[test]
fn tool_router_lists_only_enabled_methods() {
    let tools = ConditionalRoutes::tool_router().list_all();
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(names, ["always_tool", "enabled_tool", "inline_tool"]);
}

#[test]
fn prompt_router_lists_only_enabled_methods() {
    let prompts = ConditionalRoutes::prompt_router().list_all();
    let names: Vec<_> = prompts.iter().map(|prompt| prompt.name.as_str()).collect();
    assert_eq!(names, ["always_prompt", "enabled_prompt"]);
}

#[test]
fn tool_router_can_be_empty_in_one_configuration() {
    assert!(
        ConditionalRoutes::disabled_tool_router()
            .list_all()
            .is_empty()
    );
}
