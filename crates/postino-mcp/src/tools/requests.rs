//! Request (`.postino`) CRUD tools for Postino workspaces.
//!
//! Request files are accepted and returned as native `.postino` text (validated through
//! `postino_format::parse`), avoiding lossy DTO conversions.

use std::fs;
use std::path::{Path, PathBuf};

use postino_core::{Auth, Body, Request};
use postino_workspace::{COLLECTION_FILE, Folder, Node, RequestEntry, WorkspaceError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::McpServerError;
use crate::security::resolve_within_workspace;
use crate::tools::open_workspace;

/// Folder names that Postino reserves or skips during workspace scanning.
const RESERVED_FOLDER_NAMES: [&str; 2] = ["target", "node_modules"];

/// Top-level folder name reserved for environment files.
const ENVIRONMENTS_FOLDER: &str = "environments";

/// File extension of Postino request files.
const REQUEST_SUFFIX: &str = ".postino";

/// Summary of a `.postino` request in the workspace tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestSummary {
    /// Workspace-relative request id using `/` separators (e.g. `"auth/login.postino"`).
    pub id: String,
    /// Display name (filename without `.postino`).
    pub name: String,
    /// HTTP method (`GET`, `POST`, ...), or `None` when the file failed to parse.
    pub method: Option<String>,
    /// Parse or read error message if the request file is currently broken.
    pub broken: Option<String>,
    /// OAuth 2.0 profile name when the request uses `::: auth oauth2`.
    pub oauth_profile: Option<String>,
}

/// Parsed metadata summary extracted from a `.postino` request alongside its raw content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestMetadata {
    /// HTTP method.
    pub method: String,
    /// Raw URL template (before `{{ }}` interpolation).
    pub url: String,
    /// Number of header entries (enabled and disabled).
    pub header_count: usize,
    /// Number of `::: query` entries.
    pub query_count: usize,
    /// Number of `::: path` entries.
    pub path_count: usize,
    /// Authorization type (`none`, `inherit`, `basic`, `bearer`, `apikey`, `oauth2`).
    pub auth_type: String,
    /// Body type (`none`, `json`, `text`, `xml`, `form`, `multipart`).
    pub body_type: String,
    /// Whether a non-empty `::: pre` script is present.
    pub has_pre_script: bool,
    /// Whether a non-empty `::: post` script is present.
    pub has_post_script: bool,
    /// Whether a non-empty `::: docs` section is present.
    pub has_docs: bool,
}

/// Input for `list_requests`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListRequestsInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Optional workspace-relative collection folder id to filter results to that subtree.
    #[serde(default)]
    pub folder_id: Option<String>,
}

/// Output for `list_requests`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListRequestsOutput {
    /// Requests in natural workspace tree order.
    pub requests: Vec<RequestSummary>,
}

/// Lists `.postino` requests in the workspace, optionally filtered to a collection folder subtree.
pub fn list_requests(input: ListRequestsInput) -> Result<ListRequestsOutput, McpServerError> {
    let (root, workspace) = open_workspace(&input.workspace_root)?;
    let mut requests = Vec::new();
    match input.folder_id.as_deref() {
        Some(folder_id) => {
            validate_folder_id(folder_id)?;
            let dir = resolve_within_workspace(&root, folder_id)?;
            if !dir.is_dir() {
                return Err(McpServerError::Workspace(WorkspaceError::NotFound(
                    folder_id.to_string(),
                )));
            }
            if let Some(folder) = find_folder(workspace.tree(), folder_id) {
                collect_requests(&folder.children, &mut requests);
            }
        }
        None => collect_requests(workspace.tree(), &mut requests),
    }
    Ok(ListRequestsOutput { requests })
}

fn collect_requests(nodes: &[Node], out: &mut Vec<RequestSummary>) {
    for node in nodes {
        match node {
            Node::Folder(folder) => collect_requests(&folder.children, out),
            Node::Request(entry) => out.push(summary_of(entry)),
        }
    }
}

fn summary_of(entry: &RequestEntry) -> RequestSummary {
    RequestSummary {
        id: entry.id.clone(),
        name: entry.name.clone(),
        method: entry.method.as_ref().map(ToString::to_string),
        broken: entry.broken.clone(),
        oauth_profile: entry.oauth_profile.clone(),
    }
}

fn find_folder<'a>(nodes: &'a [Node], folder_id: &str) -> Option<&'a Folder> {
    for node in nodes {
        if let Node::Folder(folder) = node {
            if folder.id == folder_id {
                return Some(folder);
            }
            if let Some(found) = find_folder(&folder.children, folder_id) {
                return Some(found);
            }
        }
    }
    None
}

/// Input for `get_request`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetRequestInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative request id (e.g. `"auth/login.postino"`).
    pub request_id: String,
}

/// Output for `get_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GetRequestOutput {
    /// Workspace-relative request id.
    pub id: String,
    /// Raw verbatim `.postino` file content.
    pub raw_content: String,
    /// Parsed request metadata summary.
    pub metadata: RequestMetadata,
    /// Ancestor collection folder ids (outermost to innermost) that have `.collection.postino`.
    pub collection_chain: Vec<String>,
}

/// Reads a `.postino` request file, returning its verbatim raw content, parsed metadata, and
/// enclosing collection inheritance chain.
pub fn get_request(input: GetRequestInput) -> Result<GetRequestOutput, McpServerError> {
    validate_request_id(&input.request_id)?;
    let (root, workspace) = open_workspace(&input.workspace_root)?;
    let path = resolve_existing_request_file(&root, &input.request_id)?;

    let raw_content =
        fs::read_to_string(&path).map_err(|source| McpServerError::Io { path, source })?;
    let parsed = postino_format::parse(&raw_content)?;
    let collection_chain = workspace
        .collection_chain(&input.request_id)?
        .into_iter()
        .map(|(folder_id, _)| folder_id)
        .collect();

    Ok(GetRequestOutput {
        id: input.request_id,
        raw_content,
        metadata: metadata_of(&parsed),
        collection_chain,
    })
}

/// Input for `create_request`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateRequestInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Optional parent collection folder id (omit or `null` for workspace root).
    #[serde(default)]
    pub parent_id: Option<String>,
    /// New request name (without `.postino` extension).
    pub name: String,
    /// Optional complete native `.postino` file content. When omitted, creates a default blank
    /// `GET https://example.com` request.
    #[serde(default)]
    pub content: Option<String>,
}

/// Output for `create_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CreateRequestOutput {
    /// Workspace-relative id of the created `.postino` request.
    pub id: String,
    /// Parsed metadata of the created request.
    pub metadata: RequestMetadata,
}

/// Creates a new `.postino` request file, validating optional native `.postino` content with
/// `postino-format` before writing.
pub fn create_request(input: CreateRequestInput) -> Result<CreateRequestOutput, McpServerError> {
    validate_request_name(&input.name)?;
    if let Some(parent_id) = input.parent_id.as_deref() {
        validate_folder_id(parent_id)?;
    }

    let parsed = match input.content.as_deref() {
        Some(raw) => Some(postino_format::parse(raw)?),
        None => None,
    };

    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    if let Some(parent_id) = input.parent_id.as_deref() {
        let dir = resolve_within_workspace(&root, parent_id)?;
        if !dir.is_dir() {
            return Err(McpServerError::Workspace(WorkspaceError::NotFound(
                parent_id.to_string(),
            )));
        }
    }

    let id = workspace.create_request(input.parent_id.as_deref(), &input.name)?;
    let final_request = if let Some(request) = parsed {
        if let Err(error) = workspace.save_request(&id, &request) {
            let _ = workspace.delete(&id);
            return Err(error.into());
        }
        request
    } else {
        workspace.load_request(&id)?
    };

    Ok(CreateRequestOutput {
        id,
        metadata: metadata_of(&final_request),
    })
}

/// Input for `update_request`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpdateRequestInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative request id (e.g. `"auth/login.postino"`).
    pub request_id: String,
    /// Complete native `.postino` file content.
    pub content: String,
}

/// Output for `update_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateRequestOutput {
    /// Workspace-relative request id.
    pub id: String,
    /// Parsed metadata of the saved request.
    pub metadata: RequestMetadata,
}

/// Validates complete native `.postino` content with `postino-format` and atomically updates an
/// existing request via `Workspace::save_request`.
pub fn update_request(input: UpdateRequestInput) -> Result<UpdateRequestOutput, McpServerError> {
    validate_request_id(&input.request_id)?;
    let parsed = postino_format::parse(&input.content)?;

    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_request_file(&root, &input.request_id)?;
    workspace.save_request(&input.request_id, &parsed)?;

    Ok(UpdateRequestOutput {
        id: input.request_id,
        metadata: metadata_of(&parsed),
    })
}

/// Input for `rename_request`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenameRequestInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Existing workspace-relative request id (e.g. `"auth/login.postino"`).
    pub request_id: String,
    /// New request name (without `.postino` extension; kept in the same parent folder).
    pub new_name: String,
}

/// Output for `rename_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RenameRequestOutput {
    /// Previous request id.
    pub old_id: String,
    /// New request id.
    pub new_id: String,
}

/// Renames an existing `.postino` request within its parent folder.
pub fn rename_request(input: RenameRequestInput) -> Result<RenameRequestOutput, McpServerError> {
    validate_request_id(&input.request_id)?;
    validate_request_name(&input.new_name)?;

    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_request_file(&root, &input.request_id)?;
    let new_id = workspace.rename(&input.request_id, &input.new_name)?;

    Ok(RenameRequestOutput {
        old_id: input.request_id,
        new_id,
    })
}

/// Input for `delete_request`.
///
/// DESTRUCTIVE: permanently deletes the `.postino` request file from disk.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeleteRequestInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative request id to permanently delete.
    pub request_id: String,
    /// Must be `true` to confirm permanently deleting the `.postino` file.
    #[serde(default)]
    pub confirm: bool,
}

/// Output for `delete_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteRequestOutput {
    /// Deleted request id.
    pub id: String,
    /// Always `true` when deletion succeeded.
    pub deleted: bool,
}

/// Permanently deletes a `.postino` request file. Requires `confirm: true`.
pub fn delete_request(input: DeleteRequestInput) -> Result<DeleteRequestOutput, McpServerError> {
    validate_request_id(&input.request_id)?;
    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_request_file(&root, &input.request_id)?;

    if !input.confirm {
        return Err(McpServerError::ConfirmationRequired(format!(
            "deleting request {:?} will permanently remove the file; re-run with confirm: true",
            input.request_id
        )));
    }

    workspace.delete(&input.request_id)?;
    Ok(DeleteRequestOutput {
        id: input.request_id,
        deleted: true,
    })
}

/// Validates a workspace-relative `.postino` request id (rejecting traversal, hidden/system
/// folders, `.collection.postino`, and non-`.postino` files).
pub(crate) fn validate_request_id(request_id: &str) -> Result<(), McpServerError> {
    if request_id.is_empty() {
        return Err(McpServerError::InvalidInput(
            "request_id cannot be empty".to_string(),
        ));
    }
    if request_id.contains('\\') {
        return Err(McpServerError::InvalidInput(format!(
            "request_id {request_id:?} must use '/' separators"
        )));
    }
    let segments: Vec<&str> = request_id.split('/').collect();
    for (index, segment) in segments.iter().enumerate() {
        if segment.is_empty() || *segment == "." || *segment == ".." {
            return Err(McpServerError::PathOutsideWorkspace(request_id.to_string()));
        }
        let is_file = index + 1 == segments.len();
        if is_file {
            if *segment == COLLECTION_FILE
                || segment.starts_with('.')
                || !segment.ends_with(REQUEST_SUFFIX)
                || segment.len() == REQUEST_SUFFIX.len()
            {
                return Err(McpServerError::InvalidInput(format!(
                    "request_id {request_id:?} must name a .postino request file"
                )));
            }
        } else if is_disallowed_folder_segment(segment, index == 0) {
            return Err(McpServerError::InvalidInput(format!(
                "request_id {request_id:?} targets a reserved or system directory"
            )));
        }
    }
    Ok(())
}

/// Resolves an existing `.postino` request file under `canonical_root`.
pub(crate) fn resolve_existing_request_file(
    canonical_root: &Path,
    request_id: &str,
) -> Result<PathBuf, McpServerError> {
    let resolved = resolve_within_workspace(canonical_root, request_id)?;
    if !resolved.is_file() {
        return Err(McpServerError::Workspace(WorkspaceError::NotFound(
            request_id.to_string(),
        )));
    }
    Ok(resolved)
}

fn validate_folder_id(folder_id: &str) -> Result<(), McpServerError> {
    if folder_id.is_empty() || folder_id.contains('\\') {
        return Err(McpServerError::InvalidInput(format!(
            "invalid folder_id {folder_id:?}"
        )));
    }
    for (index, segment) in folder_id.split('/').enumerate() {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(McpServerError::PathOutsideWorkspace(folder_id.to_string()));
        }
        if is_disallowed_folder_segment(segment, index == 0) {
            return Err(McpServerError::InvalidInput(format!(
                "folder {folder_id:?} targets a reserved or system directory"
            )));
        }
    }
    Ok(())
}

fn validate_request_name(name: &str) -> Result<(), McpServerError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || name.contains(['/', '\\']) || trimmed.starts_with('.') {
        return Err(McpServerError::InvalidInput(format!(
            "invalid request name {name:?}"
        )));
    }
    Ok(())
}

fn is_disallowed_folder_segment(segment: &str, is_top_level: bool) -> bool {
    segment.starts_with('.')
        || RESERVED_FOLDER_NAMES
            .iter()
            .any(|reserved| segment.eq_ignore_ascii_case(reserved))
        || (is_top_level && segment.eq_ignore_ascii_case(ENVIRONMENTS_FOLDER))
}

fn metadata_of(request: &Request) -> RequestMetadata {
    let auth_type = match &request.auth {
        Auth::None => "none",
        Auth::Inherit => "inherit",
        Auth::Basic { .. } => "basic",
        Auth::Bearer { .. } => "bearer",
        Auth::ApiKey { .. } => "apikey",
        Auth::OAuth2 { .. } => "oauth2",
    };
    let body_type = match &request.body {
        Body::None => "none",
        Body::Json(_) => "json",
        Body::Text(_) => "text",
        Body::Xml(_) => "xml",
        Body::Form(_) => "form",
        Body::Multipart(_) => "multipart",
    };
    RequestMetadata {
        method: request.method.to_string(),
        url: request.url.clone(),
        header_count: request.headers.len(),
        query_count: request.query.len(),
        path_count: request.path.len(),
        auth_type: auth_type.to_string(),
        body_type: body_type.to_string(),
        has_pre_script: !request.pre_script.trim().is_empty(),
        has_post_script: !request.post_script.trim().is_empty(),
        has_docs: !request.docs.trim().is_empty(),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn temp_root() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_string_lossy().into_owned();
        (dir, root)
    }

    #[test]
    fn request_crud_preserves_native_format_and_guards_delete() {
        let (dir, root) = temp_root();
        fs::create_dir_all(dir.path().join("auth")).unwrap();
        fs::write(dir.path().join("auth/.collection.postino"), "X-Team: api\n").unwrap();

        let native = "\
POST {{baseUrl}}/users/:id
Content-Type: application/json
# X-Debug: 1

::: path
id = 42

::: query
verbose = true

::: auth bearer
token = {{token}}

::: body json
{\"name\":\"Ada\"}

::: pre
vars.set(\"rid\", util.uuid());

::: post
test(\"ok\", () => expect(res.status).toBe(201));

::: docs
Creates a user.
";

        let created = create_request(CreateRequestInput {
            workspace_root: root.clone(),
            parent_id: Some("auth".to_string()),
            name: "create-user".to_string(),
            content: Some(native.to_string()),
        })
        .unwrap();
        assert_eq!(created.id, "auth/create-user.postino");
        assert_eq!(created.metadata.method, "POST");
        assert_eq!(created.metadata.body_type, "json");
        assert_eq!(created.metadata.path_count, 1);

        // List filtered by folder_id.
        let listed = list_requests(ListRequestsInput {
            workspace_root: root.clone(),
            folder_id: Some("auth".to_string()),
        })
        .unwrap();
        assert_eq!(listed.requests.len(), 1);
        assert_eq!(listed.requests[0].id, "auth/create-user.postino");
        assert_eq!(listed.requests[0].method.as_deref(), Some("POST"));

        // Get returns verbatim native content, metadata, and collection chain.
        let fetched = get_request(GetRequestInput {
            workspace_root: root.clone(),
            request_id: "auth/create-user.postino".to_string(),
        })
        .unwrap();
        assert_eq!(fetched.raw_content, native);
        assert_eq!(fetched.collection_chain, vec!["auth"]);
        assert!(fetched.metadata.has_pre_script);
        assert!(fetched.metadata.has_post_script);
        assert!(fetched.metadata.has_docs);

        // Update with new native content.
        let updated_content = "GET {{baseUrl}}/health\n";
        let updated = update_request(UpdateRequestInput {
            workspace_root: root.clone(),
            request_id: "auth/create-user.postino".to_string(),
            content: updated_content.to_string(),
        })
        .unwrap();
        assert_eq!(updated.metadata.method, "GET");
        assert_eq!(
            fs::read_to_string(dir.path().join("auth/create-user.postino")).unwrap(),
            updated_content
        );

        // Rename keeps .postino extension.
        let renamed = rename_request(RenameRequestInput {
            workspace_root: root.clone(),
            request_id: "auth/create-user.postino".to_string(),
            new_name: "health-check".to_string(),
        })
        .unwrap();
        assert_eq!(renamed.new_id, "auth/health-check.postino");

        // Delete requires confirm: true.
        let err = delete_request(DeleteRequestInput {
            workspace_root: root.clone(),
            request_id: "auth/health-check.postino".to_string(),
            confirm: false,
        })
        .unwrap_err();
        assert!(matches!(err, McpServerError::ConfirmationRequired(_)));
        assert!(dir.path().join("auth/health-check.postino").is_file());

        let deleted = delete_request(DeleteRequestInput {
            workspace_root: root,
            request_id: "auth/health-check.postino".to_string(),
            confirm: true,
        })
        .unwrap();
        assert!(deleted.deleted);
        assert!(!dir.path().join("auth/health-check.postino").exists());
    }

    #[test]
    fn request_validation_rejects_traversal_system_dirs_and_invalid_syntax() {
        let (dir, root) = temp_root();
        fs::create_dir_all(dir.path().join("environments")).unwrap();
        fs::write(dir.path().join("environments/dev.env"), "A=1\n").unwrap();

        for bad_id in [
            "",
            ".collection.postino",
            "auth/.collection.postino",
            "environments/dev.env",
            "environments/evil.postino",
            ".git/config.postino",
            "../outside.postino",
            "plain.txt",
        ] {
            assert!(
                get_request(GetRequestInput {
                    workspace_root: root.clone(),
                    request_id: bad_id.to_string(),
                })
                .is_err(),
                "expected error for {bad_id:?}"
            );
        }

        // Invalid syntax fails before creating a file on disk.
        let err = create_request(CreateRequestInput {
            workspace_root: root,
            parent_id: None,
            name: "broken".to_string(),
            content: Some("lowercase https://example.com\n".to_string()),
        })
        .unwrap_err();
        assert!(matches!(err, McpServerError::Format(_)));
        assert!(!dir.path().join("broken.postino").exists());
    }
}
