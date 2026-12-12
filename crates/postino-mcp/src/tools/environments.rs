//! Environment CRUD tools for Postino workspaces (`.env` and `.local.env`).

use postino_core::log_safe::REDACTED;
use postino_workspace::{EnvChange, EnvLayer, WorkspaceError, validate_environment_name};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::McpServerError;
use crate::tools::open_workspace;

/// Which layer file of an environment a variable belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum EnvLayerInput {
    /// `environments/<name>.env` (versioned in git).
    Base,
    /// `environments/<name>.local.env` (gitignored secrets, overrides base).
    Local,
}

impl From<EnvLayerInput> for EnvLayer {
    fn from(layer: EnvLayerInput) -> Self {
        match layer {
            EnvLayerInput::Base => EnvLayer::Base,
            EnvLayerInput::Local => EnvLayer::Local,
        }
    }
}

/// A single environment variable key/value entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnvVarEntry {
    /// Variable name.
    pub key: String,
    /// Variable value (masked as `"***"` for local secrets unless `include_secrets` is `true`).
    pub value: String,
}

/// Input for `list_environments`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListEnvironmentsInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
}

/// Output for `list_environments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListEnvironmentsOutput {
    /// Environment names in workspace display order.
    pub environments: Vec<String>,
}

/// Lists all environments in `environments/` (respecting `.postino/project.toml` ordering).
pub fn list_environments(
    input: ListEnvironmentsInput,
) -> Result<ListEnvironmentsOutput, McpServerError> {
    let (_root, workspace) = open_workspace(&input.workspace_root)?;
    let environments = workspace.list_environments()?;
    Ok(ListEnvironmentsOutput { environments })
}

/// Input for `get_environment`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GetEnvironmentInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Environment name (without `.env` or `.local.env` extension).
    pub name: String,
    /// When `true`, returns unmasked values from `.local.env`. Defaults to `false` (masked).
    #[serde(default)]
    pub include_secrets: bool,
}

/// Output for `get_environment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GetEnvironmentOutput {
    /// Environment name.
    pub name: String,
    /// Whether `environments/<name>.env` exists.
    pub has_base: bool,
    /// Whether `environments/<name>.local.env` exists.
    pub has_local: bool,
    /// Variables in `environments/<name>.env`, in file order.
    pub base: Vec<EnvVarEntry>,
    /// Variables in `environments/<name>.local.env`, in file order (values masked by default).
    pub local: Vec<EnvVarEntry>,
    /// Whether `local` values were masked in this response.
    pub secrets_masked: bool,
}

/// Reads an environment split into `base` (`.env`) and `local` (`.local.env`) layers.
///
/// Local secret values are masked as `"***"` by default unless `include_secrets` is `true`.
pub fn get_environment(input: GetEnvironmentInput) -> Result<GetEnvironmentOutput, McpServerError> {
    validate_environment_name(&input.name)?;
    let (_root, workspace) = open_workspace(&input.workspace_root)?;
    let layers = workspace.load_environment_layers(&input.name)?;

    let has_base = layers.base.is_some();
    let has_local = layers.local.is_some();
    let base = layers
        .base
        .unwrap_or_default()
        .into_iter()
        .map(|kv| EnvVarEntry {
            key: kv.key,
            value: kv.value,
        })
        .collect();
    let secrets_masked = !input.include_secrets;
    let local = layers
        .local
        .unwrap_or_default()
        .into_iter()
        .map(|kv| EnvVarEntry {
            key: kv.key,
            value: if secrets_masked {
                REDACTED.to_string()
            } else {
                kv.value
            },
        })
        .collect();

    Ok(GetEnvironmentOutput {
        name: input.name,
        has_base,
        has_local,
        base,
        local,
        secrets_masked,
    })
}

/// Input for `create_environment`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CreateEnvironmentInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// New environment name (single plain filename, cannot end in `.local`).
    pub name: String,
    /// Optional initial variables for `environments/<name>.env`.
    #[serde(default)]
    pub base: Vec<EnvVarEntry>,
    /// Optional initial secret variables for `environments/<name>.local.env`.
    #[serde(default)]
    pub local: Vec<EnvVarEntry>,
}

/// Output for `create_environment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CreateEnvironmentOutput {
    /// Created environment name.
    pub name: String,
    /// Number of initial base variables written.
    pub base_count: usize,
    /// Number of initial local variables written.
    pub local_count: usize,
}

/// Creates a new environment (`environments/<name>.env`) with optional initial base/local values.
pub fn create_environment(
    input: CreateEnvironmentInput,
) -> Result<CreateEnvironmentOutput, McpServerError> {
    validate_environment_name(&input.name)?;
    let (_root, workspace) = open_workspace(&input.workspace_root)?;

    let base_count = input.base.len();
    let local_count = input.local.len();
    let mut changes = Vec::with_capacity(base_count + local_count);
    for entry in input.base {
        changes.push(EnvChange::Set {
            layer: EnvLayer::Base,
            key: entry.key,
            value: entry.value,
        });
    }
    for entry in input.local {
        changes.push(EnvChange::Set {
            layer: EnvLayer::Local,
            key: entry.key,
            value: entry.value,
        });
    }

    workspace.create_environment(&input.name)?;
    if !changes.is_empty()
        && let Err(error) = workspace.apply_env_updates(&input.name, &changes)
    {
        // Clean up the newly created empty file so a validation error leaves no partial state.
        let _ = workspace.delete_environment(&input.name);
        return Err(error.into());
    }

    Ok(CreateEnvironmentOutput {
        name: input.name,
        base_count,
        local_count,
    })
}

/// One variable edit operation for `update_environment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EnvUpdateOp {
    /// Sets `key` to `value` in `layer` (creates `.local.env` on first local write).
    Set {
        /// Target file layer (`base` or `local`).
        layer: EnvLayerInput,
        /// Variable name.
        key: String,
        /// New variable value (single line).
        value: String,
    },
    /// Removes `key` from `layer`.
    Unset {
        /// Target file layer (`base` or `local`).
        layer: EnvLayerInput,
        /// Variable name to remove.
        key: String,
    },
    /// Renames `from` to `to` in `layer`, preserving its position and value.
    Rename {
        /// Target file layer (`base` or `local`).
        layer: EnvLayerInput,
        /// Existing variable name.
        from: String,
        /// New variable name.
        to: String,
    },
}

/// Input for `update_environment`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpdateEnvironmentInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Existing environment name.
    pub name: String,
    /// Ordered list of variable updates to apply across `base` and `local` layers.
    pub changes: Vec<EnvUpdateOp>,
}

/// Output for `update_environment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateEnvironmentOutput {
    /// Updated environment name.
    pub name: String,
    /// Number of operations applied.
    pub applied: usize,
}

/// Applies ordered `set`, `unset`, and `rename` operations to an existing environment's `.env`
/// and `.local.env` files, preserving comments, blank lines, and untouched entries.
pub fn update_environment(
    input: UpdateEnvironmentInput,
) -> Result<UpdateEnvironmentOutput, McpServerError> {
    validate_environment_name(&input.name)?;
    let (_root, workspace) = open_workspace(&input.workspace_root)?;
    // Ensure the environment exists before applying updates (avoid silently creating one).
    let _ = workspace.load_environment_layers(&input.name)?;

    let ws_changes: Vec<EnvChange> = input
        .changes
        .into_iter()
        .map(|op| match op {
            EnvUpdateOp::Set { layer, key, value } => EnvChange::Set {
                layer: layer.into(),
                key,
                value,
            },
            EnvUpdateOp::Unset { layer, key } => EnvChange::Remove {
                layer: layer.into(),
                key,
            },
            EnvUpdateOp::Rename { layer, from, to } => EnvChange::Rename {
                layer: layer.into(),
                from,
                to,
            },
        })
        .collect();
    let applied = ws_changes.len();
    workspace.apply_env_updates(&input.name, &ws_changes)?;

    Ok(UpdateEnvironmentOutput {
        name: input.name,
        applied,
    })
}

/// Input for `rename_environment`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RenameEnvironmentInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Existing environment name.
    pub name: String,
    /// New environment name (single plain filename, cannot end in `.local`).
    pub new_name: String,
}

/// Output for `rename_environment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RenameEnvironmentOutput {
    /// Previous environment name.
    pub old_name: String,
    /// New environment name.
    pub new_name: String,
}

/// Renames an environment (both `.env` and `.local.env`, plus `.postino/project.toml` references).
pub fn rename_environment(
    input: RenameEnvironmentInput,
) -> Result<RenameEnvironmentOutput, McpServerError> {
    validate_environment_name(&input.name)?;
    validate_environment_name(&input.new_name)?;
    let (_root, workspace) = open_workspace(&input.workspace_root)?;
    workspace.rename_environment(&input.name, &input.new_name)?;
    Ok(RenameEnvironmentOutput {
        old_name: input.name,
        new_name: input.new_name,
    })
}

/// Input for `delete_environment`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeleteEnvironmentInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Environment name to delete.
    pub name: String,
    /// Must be `true` to confirm permanently deleting both `.env` and `.local.env`.
    #[serde(default)]
    pub confirm: bool,
}

/// Output for `delete_environment`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteEnvironmentOutput {
    /// Deleted environment name.
    pub name: String,
    /// Always `true` when deletion succeeded.
    pub deleted: bool,
}

/// Permanently deletes an environment (both `.env` and `.local.env`). Requires `confirm: true`.
pub fn delete_environment(
    input: DeleteEnvironmentInput,
) -> Result<DeleteEnvironmentOutput, McpServerError> {
    validate_environment_name(&input.name)?;
    let (_root, workspace) = open_workspace(&input.workspace_root)?;
    if !input.confirm {
        // Verify the environment exists so callers get EnvironmentNotFound before confirmation.
        let layers = workspace.load_environment_layers(&input.name)?;
        let mut files = Vec::new();
        if layers.base.is_some() {
            files.push(format!("environments/{}.env", input.name));
        }
        if layers.local.is_some() {
            files.push(format!("environments/{}.local.env", input.name));
        }
        return Err(McpServerError::ConfirmationRequired(format!(
            "deleting environment {:?} will permanently remove {}; re-run with confirm: true",
            input.name,
            files.join(" and ")
        )));
    }
    workspace
        .delete_environment(&input.name)
        .map_err(|error| match error {
            WorkspaceError::EnvironmentNotFound(name) => {
                McpServerError::Workspace(WorkspaceError::EnvironmentNotFound(name))
            }
            other => McpServerError::Workspace(other),
        })?;
    Ok(DeleteEnvironmentOutput {
        name: input.name,
        deleted: true,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::fs;

    use pretty_assertions::assert_eq;

    use super::*;

    fn temp_root() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_string_lossy().into_owned();
        (dir, root)
    }

    #[test]
    fn environment_crud_layers_and_secret_masking() {
        let (dir, root) = temp_root();

        assert_eq!(
            list_environments(ListEnvironmentsInput {
                workspace_root: root.clone(),
            })
            .unwrap()
            .environments,
            Vec::<String>::new()
        );

        let created = create_environment(CreateEnvironmentInput {
            workspace_root: root.clone(),
            name: "dev".to_string(),
            base: vec![EnvVarEntry {
                key: "baseUrl".to_string(),
                value: "https://dev.example.com".to_string(),
            }],
            local: vec![EnvVarEntry {
                key: "apiKey".to_string(),
                value: "super-secret-123".to_string(),
            }],
        })
        .unwrap();
        assert_eq!(created.base_count, 1);
        assert_eq!(created.local_count, 1);

        assert_eq!(
            list_environments(ListEnvironmentsInput {
                workspace_root: root.clone(),
            })
            .unwrap()
            .environments,
            vec!["dev"]
        );

        // Default get masks local secrets.
        let masked = get_environment(GetEnvironmentInput {
            workspace_root: root.clone(),
            name: "dev".to_string(),
            include_secrets: false,
        })
        .unwrap();
        assert!(masked.has_base);
        assert!(masked.has_local);
        assert!(masked.secrets_masked);
        assert_eq!(
            masked.base,
            vec![EnvVarEntry {
                key: "baseUrl".to_string(),
                value: "https://dev.example.com".to_string(),
            }]
        );
        assert_eq!(
            masked.local,
            vec![EnvVarEntry {
                key: "apiKey".to_string(),
                value: REDACTED.to_string(),
            }]
        );

        // Opting into include_secrets returns raw local values.
        let unmasked = get_environment(GetEnvironmentInput {
            workspace_root: root.clone(),
            name: "dev".to_string(),
            include_secrets: true,
        })
        .unwrap();
        assert!(!unmasked.secrets_masked);
        assert_eq!(
            unmasked.local,
            vec![EnvVarEntry {
                key: "apiKey".to_string(),
                value: "super-secret-123".to_string(),
            }]
        );

        // Preserve comments while updating base & local layers.
        let base_path = dir.path().join("environments/dev.env");
        fs::write(
            &base_path,
            "# Dev config\nbaseUrl=https://dev.example.com\n",
        )
        .unwrap();

        update_environment(UpdateEnvironmentInput {
            workspace_root: root.clone(),
            name: "dev".to_string(),
            changes: vec![
                EnvUpdateOp::Set {
                    layer: EnvLayerInput::Base,
                    key: "baseUrl".to_string(),
                    value: "https://v2.dev.example.com".to_string(),
                },
                EnvUpdateOp::Unset {
                    layer: EnvLayerInput::Local,
                    key: "apiKey".to_string(),
                },
                EnvUpdateOp::Set {
                    layer: EnvLayerInput::Local,
                    key: "token".to_string(),
                    value: "tok-999".to_string(),
                },
            ],
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(&base_path).unwrap(),
            "# Dev config\nbaseUrl=https://v2.dev.example.com\n"
        );

        // Rename moves both files.
        rename_environment(RenameEnvironmentInput {
            workspace_root: root.clone(),
            name: "dev".to_string(),
            new_name: "staging".to_string(),
        })
        .unwrap();
        assert!(dir.path().join("environments/staging.env").is_file());
        assert!(dir.path().join("environments/staging.local.env").is_file());

        // Delete requires confirm: true.
        let err = delete_environment(DeleteEnvironmentInput {
            workspace_root: root.clone(),
            name: "staging".to_string(),
            confirm: false,
        })
        .unwrap_err();
        assert!(matches!(err, McpServerError::ConfirmationRequired(_)));
        assert!(dir.path().join("environments/staging.env").is_file());

        let deleted = delete_environment(DeleteEnvironmentInput {
            workspace_root: root.clone(),
            name: "staging".to_string(),
            confirm: true,
        })
        .unwrap();
        assert!(deleted.deleted);
        assert!(!dir.path().join("environments/staging.env").exists());
        assert!(!dir.path().join("environments/staging.local.env").exists());
    }

    #[test]
    fn environment_validation_and_rollback_on_invalid_initial_var() {
        let (dir, root) = temp_root();

        for bad in ["../escape", "a/b", "dev.local", "CON"] {
            assert!(matches!(
                create_environment(CreateEnvironmentInput {
                    workspace_root: root.clone(),
                    name: bad.to_string(),
                    base: vec![],
                    local: vec![],
                }),
                Err(McpServerError::Workspace(WorkspaceError::InvalidId(_)))
            ));
        }

        // Invalid key during create must not leave a stray empty .env file behind.
        let err = create_environment(CreateEnvironmentInput {
            workspace_root: root.clone(),
            name: "qa".to_string(),
            base: vec![EnvVarEntry {
                key: "BAD=KEY".to_string(),
                value: "1".to_string(),
            }],
            local: vec![],
        })
        .unwrap_err();
        assert!(matches!(
            err,
            McpServerError::Workspace(WorkspaceError::InvalidEnvEntry(_))
        ));
        assert!(!dir.path().join("environments/qa.env").exists());

        // Updating a missing environment fails with EnvironmentNotFound.
        let err = update_environment(UpdateEnvironmentInput {
            workspace_root: root,
            name: "missing".to_string(),
            changes: vec![EnvUpdateOp::Set {
                layer: EnvLayerInput::Base,
                key: "A".to_string(),
                value: "1".to_string(),
            }],
        })
        .unwrap_err();
        assert!(matches!(
            err,
            McpServerError::Workspace(WorkspaceError::EnvironmentNotFound(_))
        ));
    }
}
