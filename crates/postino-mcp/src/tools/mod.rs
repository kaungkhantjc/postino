//! MCP tool implementations for Postino workspaces.
//!
//! Each submodule defines `serde` + `schemars` input/output structs and synchronous handlers that
//! reuse `postino-workspace` and `postino-format` directly, ready to be wrapped by `rmcp` tool
//! routers in `server.rs`.

pub mod collections;
pub mod environments;
pub mod execute;
pub mod requests;

use std::path::PathBuf;

use postino_workspace::Workspace;

use crate::error::McpServerError;
use crate::security::validate_workspace_root;

/// Validates `workspace_root` and opens it as a [`Workspace`].
pub(crate) fn open_workspace(workspace_root: &str) -> Result<(PathBuf, Workspace), McpServerError> {
    let canonical = validate_workspace_root(workspace_root)?;
    let workspace = Workspace::open(&canonical)?;
    Ok((canonical, workspace))
}
