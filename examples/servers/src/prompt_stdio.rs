//! MCP Server demonstrating prompt functionality
//!
//! This example shows how to use prompt macros to create an MCP server
//! that provides various types of prompts to LLM clients.
//!
//! Run with MCP Inspector:
//! ```bash
//! npx @modelcontextprotocol/inspector cargo run -p mcp-server-examples --example servers_prompt_stdio
//! ```

use std::sync::Arc;

use anyhow::Result;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::prompt::PromptRouter, wrapper::Parameters},
    model::*,
    prompt, prompt_handler, prompt_router,
    schemars::JsonSchema,
    service::RequestContext,
    transport::stdio,
};
use serde::{Deserialize, Deserializer, Serialize};
use tokio::sync::RwLock;
use tracing_subscriber::{self, EnvFilter};

#[derive(Deserialize)]
#[serde(untagged)]
enum PromptList {
    Text(String),
    Array(Vec<String>),
}

impl PromptList {
    fn into_items(self) -> Vec<String> {
        match self {
            Self::Text(text) => text
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
            Self::Array(items) => items,
        }
    }
}

fn deserialize_prompt_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    PromptList::deserialize(deserializer).map(PromptList::into_items)
}

fn deserialize_optional_prompt_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Option::<PromptList>::deserialize(deserializer).map(|list| list.map(PromptList::into_items))
}

/// Arguments for the code review prompt
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Code review parameters")]
pub struct CodeReviewArgs {
    #[schemars(description = "Programming language of the code")]
    pub language: String,
    #[schemars(description = "Path to the file or code snippet")]
    pub file_path: String,
    #[schemars(description = "Focus areas for the review (comma-separated text)")]
    #[serde(default, deserialize_with = "deserialize_optional_prompt_list")]
    pub focus_areas: Option<Vec<String>>,
}

/// Arguments for the data analysis prompt
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Data analysis parameters")]
pub struct DataAnalysisArgs {
    #[schemars(description = "Type of data: 'csv', 'json', 'logs', etc.")]
    pub data_type: String,
    #[schemars(description = "What kind of analysis to perform")]
    pub analysis_type: String,
    #[schemars(description = "Additional context about the data")]
    pub context: Option<String>,
}

/// Arguments for the writing assistant prompt
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Writing assistant parameters")]
pub struct WritingAssistantArgs {
    #[schemars(description = "Type of content: 'email', 'documentation', 'blog', etc.")]
    pub content_type: String,
    #[schemars(description = "Target audience")]
    pub audience: String,
    #[schemars(description = "Writing tone: 'formal', 'casual', 'technical', etc.")]
    pub tone: Option<String>,
    #[schemars(description = "Key points to cover (comma-separated text)")]
    #[serde(deserialize_with = "deserialize_prompt_list")]
    pub key_points: Vec<String>,
}

/// Arguments for the debug assistant prompt
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(description = "Debug assistant parameters")]
pub struct DebugAssistantArgs {
    #[schemars(description = "Error message or symptom")]
    pub error_message: String,
    #[schemars(description = "Technology stack involved (comma-separated text)")]
    #[serde(deserialize_with = "deserialize_prompt_list")]
    pub stack: Vec<String>,
    #[schemars(description = "Steps already tried (comma-separated text)")]
    #[serde(default, deserialize_with = "deserialize_optional_prompt_list")]
    pub tried_solutions: Option<Vec<String>>,
}

/// Simple prompt server demonstrating various prompt patterns
#[derive(Clone)]
pub struct PromptServer {
    /// Stores user preferences that can be used in prompts
    user_preferences: Arc<RwLock<UserPreferences>>,
    prompt_router: PromptRouter<PromptServer>,
}

#[derive(Debug, Clone)]
struct UserPreferences {
    preferred_language: String,
    expertise_level: String,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            preferred_language: "English".to_string(),
            expertise_level: "intermediate".to_string(),
        }
    }
}

impl PromptServer {
    pub fn new() -> Self {
        Self {
            user_preferences: Arc::new(RwLock::new(UserPreferences::default())),
            prompt_router: Self::prompt_router(),
        }
    }
}

impl Default for PromptServer {
    fn default() -> Self {
        Self::new()
    }
}

#[prompt_router(router = "prompt_router")]
impl PromptServer {
    /// Simple greeting prompt without parameters
    #[prompt(
        name = "greeting",
        description = "A simple greeting prompt to start conversations"
    )]
    async fn greeting(&self) -> Vec<PromptMessage> {
        vec![
            PromptMessage::new_text(Role::User, "Hello! I'd like to start our conversation."),
            PromptMessage::new_text(
                Role::Assistant,
                "Hello! I'm here to help. What would you like to discuss today?",
            ),
        ]
    }

    /// Code review prompt with typed parameters
    #[prompt(
        name = "code_review",
        description = "Structured code review with language-specific best practices"
    )]
    async fn code_review(
        &self,
        Parameters(args): Parameters<CodeReviewArgs>,
    ) -> Result<GetPromptResult, McpError> {
        let prefs = self.user_preferences.read().await;
        let focus_areas = args
            .focus_areas
            .unwrap_or_else(|| vec!["correctness".to_string(), "performance".to_string()]);

        let messages = vec![
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "You are an expert {} code reviewer. The user's expertise level is {}.",
                    args.language, prefs.expertise_level
                ),
            ),
            PromptMessage::new_text(
                Role::User,
                format!(
                    "Please review the {} code at '{}'. Focus on: {}",
                    args.language,
                    args.file_path,
                    focus_areas.join(", ")
                ),
            ),
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "I'll review your {} code focusing on {}. Let me analyze the code at '{}'...",
                    args.language,
                    focus_areas.join(" and "),
                    args.file_path
                ),
            ),
        ];

        Ok(GetPromptResult::new(messages).with_description(format!(
            "Code review for {} file focusing on {}",
            args.language,
            focus_areas.join(", ")
        )))
    }

    /// Data analysis prompt demonstrating context usage
    #[prompt(
        name = "data_analysis",
        description = "Analyze data with context-aware suggestions"
    )]
    async fn data_analysis(
        &self,
        Parameters(args): Parameters<DataAnalysisArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<Vec<PromptMessage>, McpError> {
        // Log the request for debugging
        tracing::info!("Data analysis prompt requested for {} data", args.data_type);

        // Could use ctx to check for capabilities or metadata
        let _request_id = &ctx.id;

        let context = args
            .context
            .unwrap_or_else(|| "General analysis requested".to_string());

        Ok(vec![
            PromptMessage::new_text(
                Role::User,
                format!(
                    "I have {} data that needs {} analysis. Context: {}",
                    args.data_type, args.analysis_type, context
                ),
            ),
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "I'll help you analyze your {} data using {} techniques. Based on your context, \
                     I'll focus on providing actionable insights.",
                    args.data_type, args.analysis_type
                ),
            ),
        ])
    }

    /// Writing assistant with multiple conversation turns
    #[prompt(
        name = "writing_assistant",
        description = "Multi-turn writing assistance with style guidance"
    )]
    async fn writing_assistant(
        &self,
        Parameters(args): Parameters<WritingAssistantArgs>,
    ) -> GetPromptResult {
        let tone = args.tone.unwrap_or_else(|| "professional".to_string());

        let mut messages = vec![
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "You are a writing assistant helping create {} content for {}. \
                     Use a {} tone.",
                    args.content_type, args.audience, tone
                ),
            ),
            PromptMessage::new_text(
                Role::User,
                format!(
                    "I need help writing {} for {}. Key points to cover: {}",
                    args.content_type,
                    args.audience,
                    args.key_points.join(", ")
                ),
            ),
            PromptMessage::new_text(
                Role::Assistant,
                "I'll help you create that content. Let me structure it based on your key points.",
            ),
        ];

        // Add a message for each key point
        for (i, point) in args.key_points.iter().enumerate() {
            messages.push(PromptMessage::new_text(
                Role::User,
                format!("For point {}: {}, what would you suggest?", i + 1, point),
            ));
            messages.push(PromptMessage::new_text(
                Role::Assistant,
                format!("For '{}', I recommend...", point),
            ));
        }

        GetPromptResult::new(messages).with_description(format!(
            "Writing {} for {} audience with {} tone",
            args.content_type, args.audience, tone
        ))
    }

    /// Debug assistant demonstrating error handling patterns
    #[prompt(
        name = "debug_assistant",
        description = "Interactive debugging help with solution tracking"
    )]
    async fn debug_assistant(
        &self,
        Parameters(args): Parameters<DebugAssistantArgs>,
    ) -> Result<GetPromptResult, McpError> {
        if args.stack.is_empty() {
            return Err(McpError::invalid_params(
                "Technology stack cannot be empty",
                None,
            ));
        }

        let mut messages = vec![
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "You are a debugging expert for {}. Help diagnose and fix issues.",
                    args.stack.join(", ")
                ),
            ),
            PromptMessage::new_text(
                Role::User,
                format!(
                    "I'm encountering this error: {}\nStack: {}",
                    args.error_message,
                    args.stack.join(", ")
                ),
            ),
        ];

        // Add tried solutions if any
        if let Some(tried) = args.tried_solutions
            && !tried.is_empty()
        {
            messages.push(PromptMessage::new_text(
                Role::User,
                format!("I've already tried: {}", tried.join(", ")),
            ));
            messages.push(PromptMessage::new_text(
                Role::Assistant,
                "I see you've already attempted some solutions. Let me suggest different approaches.",
            ));
        }

        messages.push(PromptMessage::new_text(
            Role::Assistant,
            "Let's debug this systematically. First, let me understand the error context better.",
        ));

        Ok(GetPromptResult::new(messages).with_description(format!(
            "Debugging {} error in {}",
            args.error_message.chars().take(50).collect::<String>(),
            args.stack.first().map(|s| s.as_str()).unwrap_or("unknown")
        )))
    }

    /// Learning path prompt that uses server state
    #[prompt(
        name = "learning_path",
        description = "Generate a personalized learning path based on user preferences"
    )]
    async fn learning_path(&self) -> Result<Vec<PromptMessage>, McpError> {
        let prefs = self.user_preferences.read().await;

        Ok(vec![
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "Create a learning path for someone at {} level who prefers {} language explanations.",
                    prefs.expertise_level, prefs.preferred_language
                ),
            ),
            PromptMessage::new_text(
                Role::User,
                "What should I learn next to improve my programming skills?",
            ),
            PromptMessage::new_text(
                Role::Assistant,
                format!(
                    "Based on your {} expertise level, I recommend the following learning path...",
                    prefs.expertise_level
                ),
            ),
        ])
    }
}

#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for PromptServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_prompts().build()).with_instructions(
            "This server provides various prompt templates for code review, data analysis, \
                 writing assistance, debugging help, and personalized learning paths. \
                 All prompts are designed to provide structured, context-aware assistance.",
        )
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // Write logs and the banner to stderr; stdout carries MCP protocol messages.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    eprintln!("MCP Prompt Server Example");
    eprintln!("=======================");
    eprintln!();
    eprintln!("This server demonstrates various prompt patterns:");
    eprintln!("- Simple prompts without parameters");
    eprintln!("- Prompts with typed parameters");
    eprintln!("- Prompts using server state");
    eprintln!("- Multi-turn conversation prompts");
    eprintln!("- Error handling in prompts");
    eprintln!();
    eprintln!("To test with MCP Inspector:");
    eprintln!(
        "npx @modelcontextprotocol/inspector cargo run -p mcp-server-examples --example servers_prompt_stdio"
    );
    eprintln!();

    let server = PromptServer::new();
    let service = server.serve(stdio()).await.inspect_err(|e| {
        tracing::error!("Server error: {:?}", e);
    })?;

    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn prompt_lists_accept_text_and_arrays() -> Result<()> {
        let (server_io, client_io) = tokio::io::duplex(4096);
        let (server, client) =
            tokio::join!(PromptServer::new().serve(server_io), ().serve(client_io));
        let (server, client) = (server?, client?);

        let cases = [
            (
                "code_review",
                json!({"language": "Rust", "file_path": "lib.rs"}),
                json!({"focus_areas": "correctness, safety"}),
                json!({"focus_areas": ["correctness", "safety"]}),
                3,
            ),
            (
                "code_review",
                json!({"language": "Rust", "file_path": "lib.rs"}),
                json!({}),
                json!({"focus_areas": ["correctness", "performance"]}),
                3,
            ),
            (
                "writing_assistant",
                json!({"content_type": "blog", "audience": "Rust users"}),
                json!({"key_points": "ownership, lifetimes"}),
                json!({"key_points": ["ownership", "lifetimes"]}),
                7,
            ),
            (
                "debug_assistant",
                json!({"error_message": "Type mismatch"}),
                json!({"stack": "Rust, Tokio"}),
                json!({"stack": ["Rust", "Tokio"]}),
                3,
            ),
            (
                "debug_assistant",
                json!({"error_message": "Type mismatch", "stack": ["Rust", "Tokio"]}),
                json!({"tried_solutions": "read compiler output, checked types"}),
                json!({"tried_solutions": ["read compiler output", "checked types"]}),
                5,
            ),
        ];

        for (name, common, arguments, array_args, message_count) in cases {
            let request = |list_args: serde_json::Value| {
                let mut arguments = common.as_object().unwrap().clone();
                arguments.extend(list_args.as_object().unwrap().clone());
                GetPromptRequestParams::new(name).with_arguments(arguments)
            };
            let result = client.get_prompt(request(arguments)).await?;
            let array_result = client.get_prompt(request(array_args)).await?;
            assert_eq!(result, array_result, "{name}");
            assert_eq!(result.messages.len(), message_count, "{name}");
        }

        client.cancel().await?;
        server.waiting().await?;
        Ok(())
    }
}
