//! MCP server handler wiring all 19 Postino tools over `rmcp`'s `#[tool_router]` and
//! `#[tool_handler]`.
//!
//! Every blocking workspace or runner operation runs inside [`tokio::task::spawn_blocking`] so
//! the Tokio runtime is never stalled. Domain errors (missing files, validation errors,
//! `confirm: true` guards, path traversal rejections) are returned as structured MCP tool error
//! results (`isError: true`) with actionable messages and zero secret leakage.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use serde::Serialize;

use crate::error::McpServerError;
use crate::tools::collections::{
    self, CreateCollectionInput, DeleteCollectionInput, GetCollectionInput, ListCollectionsInput,
    RenameCollectionInput, UpdateCollectionInput,
};
use crate::tools::environments::{
    self, CreateEnvironmentInput, DeleteEnvironmentInput, GetEnvironmentInput,
    ListEnvironmentsInput, RenameEnvironmentInput, UpdateEnvironmentInput,
};
use crate::tools::execute::{self, ExecuteRequestInput, ExecutionState};
use crate::tools::requests::{
    self, CreateRequestInput, DeleteRequestInput, GetRequestInput, ListRequestsInput,
    RenameRequestInput, UpdateRequestInput,
};

/// The Postino MCP server handler holding shared execution state (bounded script engine cache,
/// per-workspace `SessionEnv`, and in-memory OAuth `MemoryStore`) for the lifetime of the STDIO
/// session.
#[derive(Clone)]
pub struct PostinoMcpServer {
    state: ExecutionState,
}

impl Default for PostinoMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl PostinoMcpServer {
    /// Creates a new [`PostinoMcpServer`] with fresh execution state and all 19 tools registered.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: ExecutionState::new(),
        }
    }
}

/// Runs a synchronous tool handler on Tokio's blocking pool and formats its result as a JSON
/// [`CallToolResult`]. Domain failures become `CallToolResult::error` so agents receive
/// structured, actionable error messages.
async fn run_blocking_tool<T, F>(work: F) -> Result<CallToolResult, ErrorData>
where
    T: Serialize + Send + 'static,
    F: FnOnce() -> Result<T, McpServerError> + Send + 'static,
{
    let outcome = tokio::task::spawn_blocking(work).await.map_err(|error| {
        ErrorData::internal_error(format!("blocking tool task failed: {error}"), None)
    })?;
    format_tool_result(outcome)
}

fn format_tool_result<T: Serialize>(
    outcome: Result<T, McpServerError>,
) -> Result<CallToolResult, ErrorData> {
    match outcome {
        Ok(payload) => {
            let json = serde_json::to_string_pretty(&payload).map_err(|error| {
                ErrorData::internal_error(format!("failed to serialize tool output: {error}"), None)
            })?;
            Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
        }
        Err(error) => {
            let body = serde_json::json!({
                "error": error.to_string(),
                "kind": error_kind(&error),
            });
            let text = serde_json::to_string_pretty(&body).unwrap_or_else(|_| error.to_string());
            Ok(CallToolResult::error(vec![ContentBlock::text(text)]))
        }
    }
}

fn error_kind(error: &McpServerError) -> &'static str {
    match error {
        McpServerError::InvalidWorkspaceRoot(_) => "invalid_workspace_root",
        McpServerError::PathOutsideWorkspace(_) => "path_outside_workspace",
        McpServerError::Workspace(_) => "workspace_error",
        McpServerError::Format(_) => "format_error",
        McpServerError::InvalidInput(_) => "invalid_input",
        McpServerError::ConfirmationRequired(_) => "confirmation_required",
        McpServerError::Io { .. } => "io_error",
        McpServerError::Server(_) => "server_error",
    }
}

#[tool_router]
impl PostinoMcpServer {
    // -------------------------------------------------------------------------
    // Environment tools (6)
    // -------------------------------------------------------------------------

    #[tool(
        name = "list_environments",
        description = "List all Postino environments in `environments/` (respecting `.postino/project.toml` order)."
    )]
    async fn list_environments(
        &self,
        Parameters(input): Parameters<ListEnvironmentsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || environments::list_environments(input)).await
    }

    #[tool(
        name = "get_environment",
        description = "Read an environment split into `base` (`.env`) and `local` (`.local.env`) layers. Local secret values are masked as `***` by default unless `include_secrets: true` is explicitly passed."
    )]
    async fn get_environment(
        &self,
        Parameters(input): Parameters<GetEnvironmentInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || environments::get_environment(input)).await
    }

    #[tool(
        name = "create_environment",
        description = "Create a new Postino environment (`environments/<name>.env`) with optional initial `base` and `local` variables."
    )]
    async fn create_environment(
        &self,
        Parameters(input): Parameters<CreateEnvironmentInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || environments::create_environment(input)).await
    }

    #[tool(
        name = "update_environment",
        description = "Apply ordered `set`, `unset`, or `rename` variable updates to an existing environment's `base` (`.env`) and/or `local` (`.local.env`) layers, preserving comments and untouched lines."
    )]
    async fn update_environment(
        &self,
        Parameters(input): Parameters<UpdateEnvironmentInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || environments::update_environment(input)).await
    }

    #[tool(
        name = "rename_environment",
        description = "Rename an environment (moves both `.env` and `.local.env` and updates `.postino/project.toml` references)."
    )]
    async fn rename_environment(
        &self,
        Parameters(input): Parameters<RenameEnvironmentInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || environments::rename_environment(input)).await
    }

    #[tool(
        name = "delete_environment",
        description = "DESTRUCTIVE: Permanently delete an environment (both `.env` and `.local.env`). Requires `confirm: true`."
    )]
    async fn delete_environment(
        &self,
        Parameters(input): Parameters<DeleteEnvironmentInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || environments::delete_environment(input)).await
    }

    // -------------------------------------------------------------------------
    // Collection tools (6)
    // -------------------------------------------------------------------------

    #[tool(
        name = "list_collections",
        description = "List all collection folders in the workspace (excluding system folders such as `environments`, `node_modules`, `target`, `.git`, and `.postino`)."
    )]
    async fn list_collections(
        &self,
        Parameters(input): Parameters<ListCollectionsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || collections::list_collections(input)).await
    }

    #[tool(
        name = "get_collection",
        description = "Read a collection folder's raw verbatim `.collection.postino` configuration (if present) alongside parsed metadata."
    )]
    async fn get_collection(
        &self,
        Parameters(input): Parameters<GetCollectionInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || collections::get_collection(input)).await
    }

    #[tool(
        name = "create_collection",
        description = "Create a new collection folder and optionally write a validated native `.collection.postino` configuration file."
    )]
    async fn create_collection(
        &self,
        Parameters(input): Parameters<CreateCollectionInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || collections::create_collection(input)).await
    }

    #[tool(
        name = "update_collection",
        description = "Validate and save complete native `.collection.postino` configuration text for an existing collection folder (an empty config removes the file)."
    )]
    async fn update_collection(
        &self,
        Parameters(input): Parameters<UpdateCollectionInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || collections::update_collection(input)).await
    }

    #[tool(
        name = "rename_collection",
        description = "Rename an existing collection folder within its parent directory."
    )]
    async fn rename_collection(
        &self,
        Parameters(input): Parameters<RenameCollectionInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || collections::rename_collection(input)).await
    }

    #[tool(
        name = "delete_collection",
        description = "DESTRUCTIVE: Permanently delete a collection directory, its `.collection.postino`, and ALL nested requests and subfolders inside it. Refuses workspace root and system directories; requires `confirm: true`."
    )]
    async fn delete_collection(
        &self,
        Parameters(input): Parameters<DeleteCollectionInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || collections::delete_collection(input)).await
    }

    // -------------------------------------------------------------------------
    // Request tools (6)
    // -------------------------------------------------------------------------

    #[tool(
        name = "list_requests",
        description = "List `.postino` request files in the workspace, optionally filtered to a collection `folder_id` subtree."
    )]
    async fn list_requests(
        &self,
        Parameters(input): Parameters<ListRequestsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || requests::list_requests(input)).await
    }

    #[tool(
        name = "get_request",
        description = "Read a `.postino` request file, returning its verbatim raw content, parsed metadata, and ancestor collection inheritance chain."
    )]
    async fn get_request(
        &self,
        Parameters(input): Parameters<GetRequestInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || requests::get_request(input)).await
    }

    #[tool(
        name = "create_request",
        description = "Create a new `.postino` request file, validating optional complete native `.postino` content before writing."
    )]
    async fn create_request(
        &self,
        Parameters(input): Parameters<CreateRequestInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || requests::create_request(input)).await
    }

    #[tool(
        name = "update_request",
        description = "Validate complete native `.postino` content and atomically save it to an existing request file."
    )]
    async fn update_request(
        &self,
        Parameters(input): Parameters<UpdateRequestInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || requests::update_request(input)).await
    }

    #[tool(
        name = "rename_request",
        description = "Rename an existing `.postino` request file within its parent folder."
    )]
    async fn rename_request(
        &self,
        Parameters(input): Parameters<RenameRequestInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || requests::rename_request(input)).await
    }

    #[tool(
        name = "delete_request",
        description = "DESTRUCTIVE: Permanently delete a `.postino` request file from disk. Requires `confirm: true`."
    )]
    async fn delete_request(
        &self,
        Parameters(input): Parameters<DeleteRequestInput>,
    ) -> Result<CallToolResult, ErrorData> {
        run_blocking_tool(move || requests::delete_request(input)).await
    }

    // -------------------------------------------------------------------------
    // Execution tool (1)
    // -------------------------------------------------------------------------

    #[tool(
        name = "execute_request",
        description = "Execute a single `.postino` request through Postino's full pipeline (OAuth, collection inheritance, pre/post scripts, HTTP, tests, console, persisted env updates). Script runtime defaults to Postino's GUI `settings.toml` (`quickjs` sandboxed or `bun` unsandboxed with local filesystem/network/node_modules access); optional `runtime` overrides only this call. `body_mode` defaults to `preview` (256 KiB post-script truncation) or `full`."
    )]
    async fn execute_request(
        &self,
        Parameters(input): Parameters<ExecuteRequestInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let state = self.state.clone();
        format_tool_result(execute::execute_request_async(state, input).await)
    }
}

#[tool_handler]
impl ServerHandler for PostinoMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("postino-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Local MCP server for Postino HTTP workspaces. Every tool accepts an absolute `workspace_root` path. Local environment secrets are masked unless `include_secrets: true`; destructive deletes require `confirm: true`.",
            )
    }
}
