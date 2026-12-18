# MCP Client Examples

This directory contains Model Context Protocol (MCP) client examples implemented in Rust. These examples demonstrate how to communicate with MCP servers using different transport methods and how to use various client APIs.

## Example List

### Git Standard I/O Client (`git_stdio.rs`)

A client that communicates with a Git-related MCP server using standard input/output.

- Launches the `uvx mcp-server-git` command as a child process
- Retrieves server information and list of available tools
- Calls the `git_status` tool to check the Git status of the current directory

### Streamable HTTP Client (`streamable_http.rs`)

A client that communicates with an MCP server using HTTP streaming transport.
- Connects to an MCP server running at `http://localhost:8000`
- Retrieves server information and list of available tools
- Calls a tool named "increment"

### Floo Remote Streamable HTTP Client (`floo_streamable_http.rs`)

A client that connects to a hosted remote MCP server instead of a local one:
[Floo](https://getfloo.com/docs/guides/mcp), a platform for building and
running production web apps with an agent (hosting, Postgres, auth, scheduled
jobs and storage, managed through MCP).

- Connects to `https://api.getfloo.com/mcp` over Streamable HTTP (override with `FLOO_MCP_URL`)
- Authenticates with a Floo API key from the `FLOO_KEY` environment variable, sent as a Bearer token via the transport's `auth_header`
- Retrieves server information and discovers Floo's tools (`list_orgs`, `list_apps`, `create_app`, `plan_deploy`, `list_deploys`, `get_logs`, `set_env_var`, and more)
- Calls the read-only `list_orgs` tool when the server offers it

Run with:

```bash
export FLOO_KEY=<your Floo API key>
cargo run -p mcp-client-examples --example clients_floo_streamable_http
```

### Modern Subscription Client (`subscriptions_streamhttp.rs`)

Uses modern discovery and `subscriptions/listen`, prints the accepted filter,
and consumes tagged notifications until graceful closure or cancellation.

- Run with `cargo run -p mcp-client-examples --example clients_subscriptions_streamhttp`

### Full-Featured Standard I/O Client (`everything_stdio.rs`)

An example demonstrating all MCP client capabilities.

- Launches `npx -y @modelcontextprotocol/server-everything` as a child process
- Retrieves server information and list of available tools
- Calls various tools, including "echo" and "longRunningOperation"
- Lists and reads available resources
- Lists and retrieves simple and complex prompts
- Lists available resource templates

### Client Collection (`collection.rs`)

An example showing how to manage multiple MCP clients.

- Creates 10 clients connected to Git servers
- Stores these clients in a HashMap
- Performs the same sequence of operations on each client
- Uses `into_dyn()` to convert services to dynamic services

### OAuth Client (`auth/oauth_client.rs`)

A client demonstrating how to authenticate with an MCP server using OAuth.

- Starts a local HTTP server to handle OAuth callbacks
- Initializes the OAuth state machine and begins the authorization flow
- Shows how to pass a configured reqwest client for OAuth discovery, registration, token exchange, and refresh requests
- Displays the authorization URL and waits for user authorization
- Establishes an authorized connection to the MCP server using the acquired access token
- Demonstrates how to use the authorized connection to retrieve available tools and prompts

### OAuth Client Credentials (`auth/client_credentials.rs`)

A client demonstrating the OAuth 2.0 Client Credentials flow from SEP-1046.

- Accepts the server URL, client ID, and client secret as command-line arguments
- Optionally accepts the issuer of the authorization server the client is registered with, and fails unless the server's metadata names that issuer
- Authenticates without an interactive browser or callback server
- Establishes an authorized connection and retrieves the available tools


### Sampling Standard I/O Client (`sampling_stdio.rs`)

A client demonstrating how to use the sampling tool.

- Launches the server example `servers_sampling_stdio`
- Connects to the server
- Retrieves server information and list of available tools
- Calls the `ask_llm` tool

### Task Standard I/O Client (`task_stdio.rs`)

A client that exercises the SEP-2663 Tasks extension lifecycle against `servers_task_stdio`
([SEP-2663](https://modelcontextprotocol.io/extensions/tasks/overview), `io.modelcontextprotocol/tasks`).

- Spawns `servers_task_stdio` as a child process over stdio
- Declares the tasks extension in its client capabilities
- Calls `quick_echo` synchronously
- Calls `slow_sum`, receives a `CreateTaskResult` (`resultType: "task"`), polls `tasks/get` honoring `pollIntervalMs`, and reads the final `CallToolResult` inlined in the completed task

### Progress Test Client (`progress_client.rs`)

A client that communicates with an MCP server using progress notifications.

- Launches the `cargo run -p mcp-client-examples --example clients_progress_client -- --transport {stdio|http|all}` to test the progress notifications
- Connects to the server using different transport methods
- Tests the progress notifications
- The http transport should run the server first


## How to Run

Each example can be run using Cargo:

```bash
# Run the Git standard I/O client example
cargo run -p mcp-client-examples --example clients_git_stdio

# Run the streamable HTTP client example
cargo run -p mcp-client-examples --example clients_streamable_http

# Run the Floo remote Streamable HTTP client example (needs a Floo API key)
FLOO_KEY=<your Floo API key> cargo run -p mcp-client-examples --example clients_floo_streamable_http

# Run the full-featured standard I/O client example
cargo run -p mcp-client-examples --example clients_everything_stdio

# Run the client collection example
cargo run -p mcp-client-examples --example clients_collection

# Run the OAuth client example
cargo run -p mcp-client-examples --example clients_oauth_client

# Run the OAuth Client Credentials example
cargo run -p mcp-client-examples --example clients_client_credentials -- \
  <server_url> <client_id> <client_secret> [expected_issuer]

# Run the sampling standard I/O client example
cargo run -p mcp-client-examples --example clients_sampling_stdio

# Run the task-based invocation client (drives servers_task_stdio)
cargo run -p mcp-client-examples --example clients_task_stdio
```

## Dependencies

These examples use the following main dependencies:

- `rmcp`: Rust implementation of the MCP client library
- `tokio`: Asynchronous runtime
- `serde` and `serde_json`: For JSON serialization and deserialization
- `tracing` and `tracing-subscriber`: For logging, not must, only for logging
- `anyhow`: Error handling, not must, only for error handling
- `axum`: For the OAuth callback HTTP server (used only in the OAuth example)
- `reqwest`: HTTP client library (used for OAuth and streamable HTTP transport)
