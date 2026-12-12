//! Error types for `postino-mcp`.

use std::path::PathBuf;

/// Failures produced by workspace validation, settings loading, or MCP server execution.
#[derive(Debug, thiserror::Error)]
pub enum McpServerError {
    /// The supplied workspace root is not a valid absolute non-root directory.
    #[error("invalid workspace root: {0}")]
    InvalidWorkspaceRoot(String),

    /// A requested path is invalid, attempts traversal, or resolves outside the workspace root.
    #[error("path escapes workspace root: {0}")]
    PathOutsideWorkspace(String),

    /// An underlying workspace error.
    #[error(transparent)]
    Workspace(#[from] postino_workspace::WorkspaceError),

    /// A `.postino` or `.collection.postino` parse error.
    #[error(transparent)]
    Format(#[from] postino_format::ParseError),

    /// Invalid tool input (such as targeting a reserved/system folder).
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// A destructive operation was invoked without explicit `confirm: true`.
    #[error("confirmation required: {0}")]
    ConfirmationRequired(String),

    /// A filesystem I/O error.
    #[error("io error at {path:?}: {source}")]
    Io {
        /// The path the operation targeted.
        path: PathBuf,
        /// The underlying OS error.
        #[source]
        source: std::io::Error,
    },

    /// A transport, runtime, or MCP protocol error.
    #[error("MCP server error: {0}")]
    Server(String),
}
