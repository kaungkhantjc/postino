//! Local STDIO Model Context Protocol (MCP) server for Postino workspaces.
//!
//! This crate isolates all Tokio and `rmcp` dependencies from the rest of the Postino workspace
//! while reusing `postino-workspace`, `postino-runner`, and the other synchronous domain crates.
//!
//! The single server entry point is [`run_stdio`], used by the standalone `postino-mcp` binary
//! and by `postino mcp` in `postino-cli`.
#![warn(missing_docs)]

pub mod error;
pub mod security;
pub mod server;
pub mod settings;
pub mod tools;

use rmcp::ServiceExt;

pub use error::McpServerError;
pub use security::{resolve_within_workspace, validate_workspace_root};
pub use server::PostinoMcpServer;
pub use settings::{UserSettings, load_user_settings, parse_user_settings, read_user_settings};

/// Runs the Postino MCP server over standard input and standard output (STDIO transport).
///
/// `stdout` is reserved exclusively for JSON-RPC frames; callers must never write logs or
/// diagnostics to `stdout`.
pub fn run_stdio() -> Result<(), McpServerError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            McpServerError::Server(format!("failed to start Tokio runtime: {error}"))
        })?;

    runtime.block_on(async {
        let server = PostinoMcpServer::new();
        let service = server
            .serve(rmcp::transport::stdio())
            .await
            .map_err(|error| McpServerError::Server(error.to_string()))?;
        service
            .waiting()
            .await
            .map_err(|error| McpServerError::Server(error.to_string()))?;
        Ok(())
    })
}
