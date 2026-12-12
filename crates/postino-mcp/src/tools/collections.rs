//! Collection (folder + `.collection.postino`) CRUD tools for Postino workspaces.
//!
//! Collection configuration is accepted and returned as native `.collection.postino` text (validated
//! through `postino_format::collection::parse`), avoiding lossy DTO conversions.

use std::fs;
use std::path::Path;

use postino_core::Auth;
use postino_workspace::{COLLECTION_FILE, Folder, Node, WorkspaceError, sanitize_file_name};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::McpServerError;
use crate::security::resolve_within_workspace;
use crate::tools::open_workspace;

/// Folder names that Postino reserves or skips during workspace scanning.
const RESERVED_FOLDER_NAMES: [&str; 2] = ["target", "node_modules"];

/// Top-level folder name reserved for environment files.
const ENVIRONMENTS_FOLDER: &str = "environments";

/// Summary of a collection folder in the workspace tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CollectionSummary {
    /// Workspace-relative folder id using `/` separators (e.g. `"auth"` or `"api/v2"`).
    pub id: String,
    /// Folder display name.
    pub name: String,
    /// Whether this folder has a `.collection.postino` settings file.
    pub has_settings: bool,
    /// Number of direct `.postino` requests in this folder.
    pub request_count: usize,
    /// Number of direct child collection folders.
    pub subfolder_count: usize,
}

/// Parsed metadata extracted from `.collection.postino` alongside the raw file content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CollectionMetadata {
    /// Number of header entries (enabled and disabled).
    pub header_count: usize,
    /// Number of `::: vars` entries (enabled and disabled).
    pub var_count: usize,
    /// Authorization type (`inherit`, `none`, `basic`, `bearer`, `apikey`, `oauth2`).
    pub auth_type: String,
    /// Whether a non-empty `::: pre` script is defined.
    pub has_pre_script: bool,
    /// Whether a non-empty `::: post` script is defined.
    pub has_post_script: bool,
}

/// Input for `list_collections`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListCollectionsInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
}

/// Output for `list_collections`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListCollectionsOutput {
    /// Collections in natural workspace tree order, excluding system folders.
    pub collections: Vec<CollectionSummary>,
}

/// Lists all collection folders discovered by `Workspace::open` (excluding `environments`,
/// `node_modules`, `target`, `.git`, `.postino`, and other hidden folders).
pub fn list_collections(
    input: ListCollectionsInput,
) -> Result<ListCollectionsOutput, McpServerError> {
    let (root, workspace) = open_workspace(&input.workspace_root)?;
    let mut collections = Vec::new();
    collect_folders(&root, workspace.tree(), &mut collections);
    Ok(ListCollectionsOutput { collections })
}

fn collect_folders(root: &Path, nodes: &[Node], out: &mut Vec<CollectionSummary>) {
    for node in nodes {
        if let Node::Folder(folder) = node {
            let mut request_count = 0;
            let mut subfolder_count = 0;
            for child in &folder.children {
                match child {
                    Node::Request(_) => request_count += 1,
                    Node::Folder(_) => subfolder_count += 1,
                }
            }
            let has_settings = root.join(&folder.id).join(COLLECTION_FILE).is_file();
            out.push(CollectionSummary {
                id: folder.id.clone(),
                name: folder.name.clone(),
                has_settings,
                request_count,
                subfolder_count,
            });
            collect_folders(root, &folder.children, out);
        }
    }
}

/// Input for `get_collection`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetCollectionInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative collection folder id (e.g. `"auth"` or `"api/v2"`).
    pub folder_id: String,
}

/// Output for `get_collection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GetCollectionOutput {
    /// Workspace-relative collection folder id.
    pub folder_id: String,
    /// Whether `.collection.postino` exists in this folder.
    pub has_settings_file: bool,
    /// Raw verbatim `.collection.postino` file content, or `None` when absent.
    pub raw_content: Option<String>,
    /// Parsed metadata summary of the collection settings.
    pub metadata: CollectionMetadata,
}

/// Reads a collection folder's raw `.collection.postino` content (if present) and parsed metadata.
pub fn get_collection(input: GetCollectionInput) -> Result<GetCollectionOutput, McpServerError> {
    validate_collection_id(&input.folder_id)?;
    let (root, workspace) = open_workspace(&input.workspace_root)?;
    let dir = resolve_existing_collection_dir(&root, &input.folder_id)?;

    let settings = workspace.load_collection(&input.folder_id)?;
    let settings_path = dir.join(COLLECTION_FILE);
    let raw_content = if settings_path.is_file() {
        Some(
            fs::read_to_string(&settings_path).map_err(|source| McpServerError::Io {
                path: settings_path,
                source,
            })?,
        )
    } else {
        None
    };

    Ok(GetCollectionOutput {
        folder_id: input.folder_id,
        has_settings_file: raw_content.is_some(),
        raw_content,
        metadata: metadata_of(&settings),
    })
}

/// Input for `create_collection`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateCollectionInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Optional parent collection folder id (omit or `null` to create at the workspace root).
    #[serde(default)]
    pub parent_id: Option<String>,
    /// New collection folder name.
    pub name: String,
    /// Optional complete native `.collection.postino` configuration text.
    #[serde(default)]
    pub config: Option<String>,
}

/// Output for `create_collection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CreateCollectionOutput {
    /// Workspace-relative id of the created collection folder.
    pub id: String,
    /// Whether a `.collection.postino` file was written.
    pub has_settings_file: bool,
}

/// Creates a new collection folder and optionally writes a validated `.collection.postino` file.
pub fn create_collection(
    input: CreateCollectionInput,
) -> Result<CreateCollectionOutput, McpServerError> {
    let is_at_root = input.parent_id.is_none();
    validate_folder_name(&input.name, is_at_root)?;
    if let Some(parent_id) = input.parent_id.as_deref() {
        validate_collection_id(parent_id)?;
    }

    // Validate native `.collection.postino` config before creating the folder on disk.
    let parsed_settings = match input.config.as_deref() {
        Some(raw) => Some(postino_format::collection::parse(raw)?),
        None => None,
    };

    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    if let Some(parent_id) = input.parent_id.as_deref() {
        let _ = resolve_existing_collection_dir(&root, parent_id)?;
    }

    let id = workspace.create_folder(input.parent_id.as_deref(), &input.name)?;
    let has_settings_file = if let Some(settings) = parsed_settings
        && !settings.is_empty()
    {
        workspace.save_collection(&id, &settings)?;
        true
    } else {
        false
    };

    Ok(CreateCollectionOutput {
        id,
        has_settings_file,
    })
}

/// Input for `update_collection`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpdateCollectionInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative collection folder id.
    pub folder_id: String,
    /// Complete native `.collection.postino` content. An empty or default-only config removes the
    /// `.collection.postino` file.
    pub config: String,
}

/// Output for `update_collection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateCollectionOutput {
    /// Workspace-relative collection folder id.
    pub folder_id: String,
    /// Whether `.collection.postino` exists after the update.
    pub has_settings_file: bool,
    /// Parsed metadata summary of the saved settings.
    pub metadata: CollectionMetadata,
}

/// Validates complete native `.collection.postino` text with `postino-format` and saves it via
/// `Workspace::save_collection` (removing the file if the settings are empty).
pub fn update_collection(
    input: UpdateCollectionInput,
) -> Result<UpdateCollectionOutput, McpServerError> {
    validate_collection_id(&input.folder_id)?;
    let parsed = postino_format::collection::parse(&input.config)?;

    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_collection_dir(&root, &input.folder_id)?;
    workspace.save_collection(&input.folder_id, &parsed)?;

    Ok(UpdateCollectionOutput {
        folder_id: input.folder_id,
        has_settings_file: !parsed.is_empty(),
        metadata: metadata_of(&parsed),
    })
}

/// Input for `rename_collection`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenameCollectionInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Existing workspace-relative collection folder id.
    pub folder_id: String,
    /// New folder name (kept in the same parent folder).
    pub new_name: String,
}

/// Output for `rename_collection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RenameCollectionOutput {
    /// Previous collection folder id.
    pub old_id: String,
    /// New collection folder id.
    pub new_id: String,
}

/// Renames an existing collection folder within its parent directory.
pub fn rename_collection(
    input: RenameCollectionInput,
) -> Result<RenameCollectionOutput, McpServerError> {
    validate_collection_id(&input.folder_id)?;
    let is_at_root = !input.folder_id.contains('/');
    validate_folder_name(&input.new_name, is_at_root)?;

    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_collection_dir(&root, &input.folder_id)?;
    let new_id = workspace.rename(&input.folder_id, &input.new_name)?;

    Ok(RenameCollectionOutput {
        old_id: input.folder_id,
        new_id,
    })
}

/// Input for `delete_collection`.
///
/// DESTRUCTIVE: permanently deletes the collection directory, its `.collection.postino` file,
/// and all nested requests and subfolders inside it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeleteCollectionInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative collection folder id to permanently delete.
    pub folder_id: String,
    /// Must be `true` to confirm destructive recursive deletion of the collection folder and all
    /// requests/subfolders inside it.
    #[serde(default)]
    pub confirm: bool,
}

/// Output for `delete_collection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteCollectionOutput {
    /// Deleted collection folder id.
    pub folder_id: String,
    /// Always `true` when deletion succeeded.
    pub deleted: bool,
}

/// Destructively deletes a collection folder and everything inside it (nested requests,
/// subfolders, and `.collection.postino`). Refuses workspace root and system directories, and
/// requires `confirm: true`.
pub fn delete_collection(
    input: DeleteCollectionInput,
) -> Result<DeleteCollectionOutput, McpServerError> {
    validate_collection_id(&input.folder_id)?;
    let (root, mut workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_collection_dir(&root, &input.folder_id)?;

    if !input.confirm {
        let request_count = find_folder(workspace.tree(), &input.folder_id)
            .map(count_requests_recursive)
            .unwrap_or(0);
        return Err(McpServerError::ConfirmationRequired(format!(
            "deleting collection {:?} will permanently remove the directory and {} request(s) inside it; re-run with confirm: true",
            input.folder_id, request_count
        )));
    }

    workspace.delete(&input.folder_id)?;
    Ok(DeleteCollectionOutput {
        folder_id: input.folder_id,
        deleted: true,
    })
}

/// Rejects empty ids, workspace root, hidden segments (`.git`, `.postino`, ...), top-level
/// `environments`, and skipped build/dependency folders (`node_modules`, `target`).
fn validate_collection_id(folder_id: &str) -> Result<(), McpServerError> {
    if folder_id.is_empty() {
        return Err(McpServerError::InvalidInput(
            "collection folder_id cannot be empty (workspace root is not a collection)".to_string(),
        ));
    }
    if folder_id.contains('\\') {
        return Err(McpServerError::InvalidInput(format!(
            "collection folder_id {folder_id:?} must use '/' separators"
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

/// Validates a single new/target folder name for `create_collection` and `rename_collection`.
fn validate_folder_name(name: &str, is_at_root: bool) -> Result<(), McpServerError> {
    if name.trim().is_empty() || name.contains(['/', '\\']) {
        return Err(McpServerError::InvalidInput(format!(
            "invalid collection name {name:?}"
        )));
    }
    if name.starts_with('.') || is_disallowed_folder_segment(name, is_at_root) {
        return Err(McpServerError::InvalidInput(format!(
            "collection name {name:?} is a reserved or hidden directory name"
        )));
    }
    let sanitized = sanitize_file_name(name);
    if is_disallowed_folder_segment(&sanitized, is_at_root) {
        return Err(McpServerError::InvalidInput(format!(
            "collection name {name:?} resolves to a reserved directory name"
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

fn resolve_existing_collection_dir(
    canonical_root: &Path,
    folder_id: &str,
) -> Result<std::path::PathBuf, McpServerError> {
    let resolved = resolve_within_workspace(canonical_root, folder_id)?;
    if !resolved.is_dir() {
        return Err(McpServerError::Workspace(WorkspaceError::NotFound(
            folder_id.to_string(),
        )));
    }
    Ok(resolved)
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

fn count_requests_recursive(folder: &Folder) -> usize {
    folder
        .children
        .iter()
        .map(|child| match child {
            Node::Request(_) => 1,
            Node::Folder(sub) => count_requests_recursive(sub),
        })
        .sum()
}

fn metadata_of(settings: &postino_core::CollectionSettings) -> CollectionMetadata {
    let auth_type = match &settings.auth {
        Auth::Inherit => "inherit",
        Auth::None => "none",
        Auth::Basic { .. } => "basic",
        Auth::Bearer { .. } => "bearer",
        Auth::ApiKey { .. } => "apikey",
        Auth::OAuth2 { .. } => "oauth2",
    };
    CollectionMetadata {
        header_count: settings.headers.len(),
        var_count: settings.vars.len(),
        auth_type: auth_type.to_string(),
        has_pre_script: !settings.pre_script.trim().is_empty(),
        has_post_script: !settings.post_script.trim().is_empty(),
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
    fn collection_crud_preserves_native_format_and_excludes_system_dirs() {
        let (dir, root) = temp_root();
        // Seed system folders that must never appear in list_collections.
        for system in [".git", ".postino", "environments", "node_modules", "target"] {
            fs::create_dir_all(dir.path().join(system)).unwrap();
        }
        fs::write(dir.path().join("environments/dev.env"), "A=1\n").unwrap();

        let native_config = "\
X-Team: core
# X-Debug: 1

::: vars
version = v2

::: auth bearer
token = {{apiToken}}

::: pre
vars.set(\"trace\", util.uuid());
";

        let created = create_collection(CreateCollectionInput {
            workspace_root: root.clone(),
            parent_id: None,
            name: "api".to_string(),
            config: Some(native_config.to_string()),
        })
        .unwrap();
        assert_eq!(created.id, "api");
        assert!(created.has_settings_file);

        // Nested collection without config.
        let nested = create_collection(CreateCollectionInput {
            workspace_root: root.clone(),
            parent_id: Some("api".to_string()),
            name: "users".to_string(),
            config: None,
        })
        .unwrap();
        assert_eq!(nested.id, "api/users");
        assert!(!nested.has_settings_file);

        // List excludes system folders and reports settings presence.
        let listed = list_collections(ListCollectionsInput {
            workspace_root: root.clone(),
        })
        .unwrap();
        assert_eq!(
            listed.collections,
            vec![
                CollectionSummary {
                    id: "api".to_string(),
                    name: "api".to_string(),
                    has_settings: true,
                    request_count: 0,
                    subfolder_count: 1,
                },
                CollectionSummary {
                    id: "api/users".to_string(),
                    name: "users".to_string(),
                    has_settings: false,
                    request_count: 0,
                    subfolder_count: 0,
                },
            ]
        );

        // Get returns exact native content plus parsed metadata.
        let fetched = get_collection(GetCollectionInput {
            workspace_root: root.clone(),
            folder_id: "api".to_string(),
        })
        .unwrap();
        assert!(fetched.has_settings_file);
        assert_eq!(fetched.raw_content.as_deref(), Some(native_config));
        assert_eq!(
            fetched.metadata,
            CollectionMetadata {
                header_count: 2,
                var_count: 1,
                auth_type: "bearer".to_string(),
                has_pre_script: true,
                has_post_script: false,
            }
        );

        // Update with empty config removes `.collection.postino`.
        let cleared = update_collection(UpdateCollectionInput {
            workspace_root: root.clone(),
            folder_id: "api".to_string(),
            config: String::new(),
        })
        .unwrap();
        assert!(!cleared.has_settings_file);
        assert!(!dir.path().join("api").join(COLLECTION_FILE).exists());

        // Rename collection.
        let renamed = rename_collection(RenameCollectionInput {
            workspace_root: root.clone(),
            folder_id: "api/users".to_string(),
            new_name: "accounts".to_string(),
        })
        .unwrap();
        assert_eq!(renamed.new_id, "api/accounts");

        // Add a request inside `api/accounts` and verify delete guard + destructive delete.
        fs::write(
            dir.path().join("api/accounts/list.postino"),
            "GET https://example.com/accounts\n",
        )
        .unwrap();

        let err = delete_collection(DeleteCollectionInput {
            workspace_root: root.clone(),
            folder_id: "api".to_string(),
            confirm: false,
        })
        .unwrap_err();
        assert!(
            matches!(&err, McpServerError::ConfirmationRequired(msg) if msg.contains("1 request(s)")),
            "unexpected error: {err:?}"
        );
        assert!(dir.path().join("api").is_dir());

        let deleted = delete_collection(DeleteCollectionInput {
            workspace_root: root,
            folder_id: "api".to_string(),
            confirm: true,
        })
        .unwrap();
        assert!(deleted.deleted);
        assert!(!dir.path().join("api").exists());
    }

    #[test]
    fn collection_blocks_system_folders_traversal_and_invalid_config() {
        let (dir, root) = temp_root();
        for system in [".git", ".postino", "environments", "node_modules", "target"] {
            fs::create_dir_all(dir.path().join(system)).unwrap();
        }

        // Cannot create a collection with a reserved or hidden name.
        for bad_name in [".git", ".postino", "environments", "node_modules", "target"] {
            assert!(
                matches!(
                    create_collection(CreateCollectionInput {
                        workspace_root: root.clone(),
                        parent_id: None,
                        name: bad_name.to_string(),
                        config: None,
                    }),
                    Err(McpServerError::InvalidInput(_))
                ),
                "expected InvalidInput for {bad_name:?}"
            );
        }

        // Cannot delete workspace root or system directories even with confirm: true.
        for bad_id in [
            "",
            ".git",
            ".postino",
            "environments",
            "node_modules",
            "target",
        ] {
            assert!(
                matches!(
                    delete_collection(DeleteCollectionInput {
                        workspace_root: root.clone(),
                        folder_id: bad_id.to_string(),
                        confirm: true,
                    }),
                    Err(McpServerError::InvalidInput(_))
                ),
                "expected InvalidInput for deleting {bad_id:?}"
            );
        }

        // Traversal rejected.
        assert!(matches!(
            delete_collection(DeleteCollectionInput {
                workspace_root: root.clone(),
                folder_id: "../outside".to_string(),
                confirm: true,
            }),
            Err(McpServerError::PathOutsideWorkspace(_))
        ));

        // Invalid `.collection.postino` config fails before creating the folder.
        let err = create_collection(CreateCollectionInput {
            workspace_root: root,
            parent_id: None,
            name: "bad-config".to_string(),
            config: Some("::: unknown_section\nfoo = bar\n".to_string()),
        })
        .unwrap_err();
        assert!(matches!(err, McpServerError::Format(_)));
        assert!(!dir.path().join("bad-config").exists());
    }
}
