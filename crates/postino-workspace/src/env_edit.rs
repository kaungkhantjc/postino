//! Editing an environment as two separate layers (`<name>.env` and `<name>.local.env`): loading
//! them apart, saving a list of changes that preserves comments, blank lines and the order of
//! every untouched line, renaming and deleting. [`Workspace::load_environment`] stays the way to
//! read the merged result for resolving variables.

use std::fs;
use std::path::PathBuf;

use postino_core::KeyValue;
use postino_format::env::{self, EnvLine};
use postino_format::project::ProjectConfig;

use crate::ENVIRONMENTS_FOLDER;
use crate::error::WorkspaceError;
use crate::ids::validate_relative_path;
use crate::project::ProjectWrite;
use crate::sanitize::sanitize_file_name;
use crate::workspace::{Workspace, atomic_write, strip_local_suffix};

/// Validates that `name` is a safe, single-segment environment name that does not conflict with
/// the `.local.env` secret layer suffix or OS-reserved/invalid file names.
///
/// Rejects empty names, multi-segment paths (`a/b`), traversal (`..`), leading/trailing dots,
/// forbidden characters, Windows reserved device names (`CON`, `NUL`, ...), and names ending in
/// `.local` (case-insensitive).
pub fn validate_environment_name(name: &str) -> Result<(), WorkspaceError> {
    validate_relative_path(name)?;
    if strip_local_suffix(name).is_some() || sanitize_file_name(name) != name {
        return Err(WorkspaceError::InvalidId(name.to_string()));
    }
    Ok(())
}

/// Which file of an environment a variable is stored in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvLayer {
    /// `environments/<name>.env`, versioned.
    Base,
    /// `environments/<name>.local.env`, gitignored, overrides the base file.
    Local,
}

/// The two files of an environment, each parsed on its own. `None` when the file does not exist.
/// Variables are in file order and duplicates are kept as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvLayers {
    /// The variables of `<name>.env`.
    pub base: Option<Vec<KeyValue>>,
    /// The variables of `<name>.local.env`.
    pub local: Option<Vec<KeyValue>>,
}

/// One edit to apply to an environment's files with [`Workspace::save_environment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvChange {
    /// Sets `key` to `value` in `layer`: replaces the first line for `key` in place, or appends
    /// a new line (creating the file if needed).
    Set {
        /// The file to write to.
        layer: EnvLayer,
        /// The variable name.
        key: String,
        /// The new value.
        value: String,
    },
    /// Removes the first line for `key` from `layer`.
    Remove {
        /// The file to edit.
        layer: EnvLayer,
        /// The variable name.
        key: String,
    },
    /// Renames the first line for `from` to `to` in `layer`, keeping its position and value.
    Rename {
        /// The file to edit.
        layer: EnvLayer,
        /// The current name.
        from: String,
        /// The new name.
        to: String,
    },
}

impl EnvChange {
    fn layer(&self) -> EnvLayer {
        match self {
            EnvChange::Set { layer, .. }
            | EnvChange::Remove { layer, .. }
            | EnvChange::Rename { layer, .. } => *layer,
        }
    }
}

impl Workspace {
    fn env_path(&self, name: &str, layer: EnvLayer) -> PathBuf {
        let file_name = match layer {
            EnvLayer::Base => format!("{name}.env"),
            EnvLayer::Local => format!("{name}.local.env"),
        };
        self.root().join(ENVIRONMENTS_FOLDER).join(file_name)
    }

    /// The path of the file of `name` holding `layer`, whether or not it exists yet.
    pub fn environment_path(&self, name: &str, layer: EnvLayer) -> PathBuf {
        self.env_path(name, layer)
    }

    /// Loads both files of the environment `name` apart. Fails with
    /// [`WorkspaceError::EnvironmentNotFound`] when neither exists.
    pub fn load_environment_layers(&self, name: &str) -> Result<EnvLayers, WorkspaceError> {
        validate_environment_name(name)
            .map_err(|_| WorkspaceError::EnvironmentNotFound(name.to_string()))?;
        let read = |layer| -> Result<Option<Vec<KeyValue>>, WorkspaceError> {
            let path = self.env_path(name, layer);
            if !path.is_file() {
                return Ok(None);
            }
            let text = fs::read_to_string(&path).map_err(|source| WorkspaceError::Io {
                path: path.clone(),
                source,
            })?;
            let variables = env::parse(&text).map_err(|source| WorkspaceError::EnvParse {
                name: name.to_string(),
                source,
            })?;
            Ok(Some(variables))
        };
        let layers = EnvLayers {
            base: read(EnvLayer::Base)?,
            local: read(EnvLayer::Local)?,
        };
        if layers.base.is_none() && layers.local.is_none() {
            return Err(WorkspaceError::EnvironmentNotFound(name.to_string()));
        }
        Ok(layers)
    }

    /// Applies `changes` to the files of the environment `name`, rewriting only the lines they
    /// touch: comments, blank lines and the order of every other line are preserved. Within a
    /// file the order of application is: every `Remove`, then every `Rename` (two phases, so a
    /// swap of two names works), then every `Set` in the given order. A file with no change is
    /// not touched, and a missing file is only created by a `Set`. Both files are parsed before
    /// either is written, so a parse error leaves them as they were.
    pub fn save_environment(
        &self,
        name: &str,
        changes: &[EnvChange],
    ) -> Result<(), WorkspaceError> {
        validate_environment_name(name)?;
        let mut pending = Vec::new();
        for layer in [EnvLayer::Base, EnvLayer::Local] {
            let layer_changes: Vec<&EnvChange> = changes
                .iter()
                .filter(|change| change.layer() == layer)
                .collect();
            if layer_changes.is_empty() {
                continue;
            }
            let path = self.env_path(name, layer);
            let existing = if path.is_file() {
                fs::read_to_string(&path).map_err(|source| WorkspaceError::Io {
                    path: path.clone(),
                    source,
                })?
            } else {
                String::new()
            };
            let mut lines =
                env::parse_lines(&existing).map_err(|source| WorkspaceError::EnvParse {
                    name: name.to_string(),
                    source,
                })?;
            apply_changes(&mut lines, &layer_changes);
            pending.push((path, env::serialize_lines(&lines)));
        }
        if pending.is_empty() {
            return Ok(());
        }
        let dir = self.root().join(ENVIRONMENTS_FOLDER);
        fs::create_dir_all(&dir).map_err(|source| WorkspaceError::Io {
            path: dir.clone(),
            source,
        })?;
        for (path, text) in pending {
            atomic_write(&path, &text)?;
        }
        Ok(())
    }

    /// Applies an ordered list of persisted `Set`/`Remove` updates to `environments/<name>.env`
    /// and `environments/<name>.local.env`, preserving comments, blank lines, and the order of
    /// untouched lines.
    ///
    /// Changes are validated before any file is touched and applied in exact order (so a `Set`
    /// followed by a `Remove` on the same key leaves it removed). A missing file is created only
    /// when at least one `Set` targets that layer; `Remove` on a missing file is a no-op.
    pub fn apply_env_updates(
        &self,
        name: &str,
        changes: &[EnvChange],
    ) -> Result<(), WorkspaceError> {
        validate_environment_name(name)?;
        for change in changes {
            match change {
                EnvChange::Set { key, value, .. } => validate_env_entry(key, Some(value))?,
                EnvChange::Remove { key, .. } => validate_env_entry(key, None)?,
                EnvChange::Rename { from, to, .. } => {
                    validate_env_entry(from, None)?;
                    validate_env_entry(to, None)?;
                }
            }
        }
        let mut pending = Vec::new();
        for layer in [EnvLayer::Base, EnvLayer::Local] {
            let layer_changes: Vec<&EnvChange> = changes
                .iter()
                .filter(|change| change.layer() == layer)
                .collect();
            if layer_changes.is_empty() {
                continue;
            }
            let path = self.env_path(name, layer);
            let exists = path.is_file();
            if !exists
                && !layer_changes
                    .iter()
                    .any(|change| matches!(change, EnvChange::Set { .. }))
            {
                continue;
            }
            let existing = if exists {
                fs::read_to_string(&path).map_err(|source| WorkspaceError::Io {
                    path: path.clone(),
                    source,
                })?
            } else {
                String::new()
            };
            let mut lines =
                env::parse_lines(&existing).map_err(|source| WorkspaceError::EnvParse {
                    name: name.to_string(),
                    source,
                })?;
            for change in &layer_changes {
                match change {
                    EnvChange::Set { key, value, .. } => env::set_variable(&mut lines, key, value),
                    EnvChange::Remove { key, .. } => {
                        env::remove_variable(&mut lines, key);
                    }
                    EnvChange::Rename { from, to, .. } => {
                        env::rename_variable(&mut lines, from, to);
                    }
                }
            }
            pending.push((path, env::serialize_lines(&lines)));
        }
        if pending.is_empty() {
            return Ok(());
        }
        let dir = self.root().join(ENVIRONMENTS_FOLDER);
        fs::create_dir_all(&dir).map_err(|source| WorkspaceError::Io {
            path: dir.clone(),
            source,
        })?;
        for (path, text) in pending {
            atomic_write(&path, &text)?;
        }
        Ok(())
    }

    /// Renames the environment `old` to `new`: both its files. Fails with
    /// [`WorkspaceError::AlreadyExists`] if `new` already has either file, and with
    /// [`WorkspaceError::InvalidId`] if `new` is not a plain file name.
    pub fn rename_environment(&self, old: &str, new: &str) -> Result<(), WorkspaceError> {
        validate_environment_name(old)?;
        validate_environment_name(new)?;
        let moves: Vec<(PathBuf, PathBuf)> = [EnvLayer::Base, EnvLayer::Local]
            .into_iter()
            .map(|layer| (self.env_path(old, layer), self.env_path(new, layer)))
            .filter(|(from, _)| from.is_file())
            .collect();
        if moves.is_empty() {
            return Err(WorkspaceError::EnvironmentNotFound(old.to_string()));
        }
        for layer in [EnvLayer::Base, EnvLayer::Local] {
            if self.env_path(new, layer).exists() {
                return Err(WorkspaceError::AlreadyExists(new.to_string()));
            }
        }
        for (from, to) in moves {
            fs::rename(&from, &to).map_err(|source| WorkspaceError::Io { path: from, source })?;
        }
        self.follow_in_project(|config| config.rename_environment(old, new));
        Ok(())
    }

    /// Copies both files of the environment `name`, secrets included, and returns the name of
    /// the copy: the original plus `suffix` (`staging copy` for `suffix` "copy"), or plus a number
    /// from 2 up when that name is taken. The files are copied byte for byte. Fails with
    /// [`WorkspaceError::EnvironmentNotFound`] when neither file exists.
    pub fn duplicate_environment(
        &self,
        name: &str,
        suffix: &str,
    ) -> Result<String, WorkspaceError> {
        validate_environment_name(name)?;
        let sources: Vec<EnvLayer> = [EnvLayer::Base, EnvLayer::Local]
            .into_iter()
            .filter(|layer| self.env_path(name, *layer).is_file())
            .collect();
        if sources.is_empty() {
            return Err(WorkspaceError::EnvironmentNotFound(name.to_string()));
        }
        let mut number = 1;
        let copy = loop {
            let candidate = if number == 1 {
                format!("{name} {suffix}")
            } else {
                format!("{name} {suffix} {number}")
            };
            let candidate = sanitize_file_name(&candidate);
            let taken = [EnvLayer::Base, EnvLayer::Local]
                .into_iter()
                .any(|layer| self.env_path(&candidate, layer).exists());
            if !taken {
                break candidate;
            }
            number += 1;
        };
        for layer in sources {
            let target = self.env_path(&copy, layer);
            fs::copy(self.env_path(name, layer), &target).map_err(|source| WorkspaceError::Io {
                path: target.clone(),
                source,
            })?;
        }
        self.follow_in_project(|config| config.duplicate_environment(name, &copy));
        Ok(copy)
    }

    /// Deletes both files of the environment `name`. Fails with
    /// [`WorkspaceError::EnvironmentNotFound`] when neither exists.
    pub fn delete_environment(&self, name: &str) -> Result<(), WorkspaceError> {
        validate_environment_name(name)?;
        let mut deleted = false;
        for layer in [EnvLayer::Base, EnvLayer::Local] {
            let path = self.env_path(name, layer);
            if path.is_file() {
                fs::remove_file(&path).map_err(|source| WorkspaceError::Io { path, source })?;
                deleted = true;
            }
        }
        if deleted {
            self.follow_in_project(|config| config.remove_environment(name));
            Ok(())
        } else {
            Err(WorkspaceError::EnvironmentNotFound(name.to_string()))
        }
    }
}

impl Workspace {
    /// Keeps `.postino/project.toml`, when it exists, in step with a rename or a delete that
    /// already happened. A file that cannot be updated is only logged: the environment change
    /// itself succeeded.
    fn follow_in_project(&self, edit: impl FnOnce(&mut ProjectConfig)) {
        if let Err(error) = self.update_project(ProjectWrite::IfExists, edit) {
            log::warn!("cannot update the workspace configuration: {error}");
        }
    }
}

/// Applies one file's changes to its lines, see [`Workspace::save_environment`] for the order.
fn apply_changes(lines: &mut Vec<EnvLine>, changes: &[&EnvChange]) {
    for change in changes {
        if let EnvChange::Remove { key, .. } = change {
            env::remove_variable(lines, key);
        }
    }
    let renames: Vec<(&str, &str)> = changes
        .iter()
        .filter_map(|change| match change {
            EnvChange::Rename { from, to, .. } => Some((from.as_str(), to.as_str())),
            _ => None,
        })
        .collect();
    // Two phases through unique temporary names, so renaming `a` to `b` while `b` is renamed to
    // `a` (or to anything else) never collides with a line that still has the target name.
    for (index, (from, _)) in renames.iter().enumerate() {
        env::rename_variable(lines, from, &format!("\u{0}rename-{index}"));
    }
    for (index, (_, to)) in renames.iter().enumerate() {
        env::rename_variable(lines, &format!("\u{0}rename-{index}"), to);
    }
    for change in changes {
        if let EnvChange::Set { key, value, .. } = change {
            env::set_variable(lines, key, value);
        }
    }
}

/// Validates that `key` (and optional `value`) can be safely written as a single `KEY=value` line.
fn validate_env_entry(key: &str, value: Option<&str>) -> Result<(), WorkspaceError> {
    let trimmed = key.trim();
    if trimmed.is_empty()
        || key != trimmed
        || key.contains(['=', '\n', '\r'])
        || key.starts_with('#')
    {
        return Err(WorkspaceError::InvalidEnvEntry(format!(
            "invalid variable name {key:?}"
        )));
    }
    if let Some(value) = value
        && value.contains(['\n', '\r'])
    {
        return Err(WorkspaceError::InvalidEnvEntry(format!(
            "value for {key:?} cannot contain line breaks"
        )));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn temp_workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(dir.path()).unwrap();
        (dir, workspace)
    }

    #[test]
    fn apply_env_updates_preserves_lines_and_creates_local_on_first_write() {
        let (_dir, workspace) = temp_workspace();
        let env_dir = workspace.root().join(ENVIRONMENTS_FOLDER);
        fs::create_dir_all(&env_dir).unwrap();
        let base_path = workspace.environment_path("dev", EnvLayer::Base);
        fs::write(&base_path, "# Base config\n\nBASE=http://old\nKEEP=yes\n").unwrap();

        workspace
            .apply_env_updates(
                "dev",
                &[
                    EnvChange::Set {
                        layer: EnvLayer::Base,
                        key: "BASE".to_string(),
                        value: "http://new".to_string(),
                    },
                    EnvChange::Set {
                        layer: EnvLayer::Local,
                        key: "TOKEN".to_string(),
                        value: "secret=123".to_string(),
                    },
                ],
            )
            .unwrap();

        assert_eq!(
            fs::read_to_string(&base_path).unwrap(),
            "# Base config\n\nBASE=http://new\nKEEP=yes\n"
        );
        let local_path = workspace.environment_path("dev", EnvLayer::Local);
        assert_eq!(
            fs::read_to_string(&local_path).unwrap(),
            "TOKEN=secret=123\n"
        );
    }

    #[test]
    fn apply_env_updates_respects_call_order_and_skips_missing_file_on_remove() {
        let (_dir, workspace) = temp_workspace();
        workspace
            .apply_env_updates(
                "dev",
                &[EnvChange::Remove {
                    layer: EnvLayer::Local,
                    key: "MISSING".to_string(),
                }],
            )
            .unwrap();
        assert!(!workspace.environment_path("dev", EnvLayer::Local).exists());

        workspace
            .apply_env_updates(
                "dev",
                &[
                    EnvChange::Set {
                        layer: EnvLayer::Local,
                        key: "TEMP".to_string(),
                        value: "1".to_string(),
                    },
                    EnvChange::Remove {
                        layer: EnvLayer::Local,
                        key: "TEMP".to_string(),
                    },
                ],
            )
            .unwrap();
        let local_path = workspace.environment_path("dev", EnvLayer::Local);
        assert_eq!(fs::read_to_string(&local_path).unwrap(), "");
    }

    #[test]
    fn apply_env_updates_rejects_invalid_keys_and_multiline_values() {
        let (_dir, workspace) = temp_workspace();
        for bad_key in ["", "  ", "A=B", "#COMMENT", "A\nB", " LEADING"] {
            let err = workspace
                .apply_env_updates(
                    "dev",
                    &[EnvChange::Set {
                        layer: EnvLayer::Local,
                        key: bad_key.to_string(),
                        value: "ok".to_string(),
                    }],
                )
                .unwrap_err();
            assert!(
                matches!(err, WorkspaceError::InvalidEnvEntry(_)),
                "expected InvalidEnvEntry for key {bad_key:?}, got {err:?}"
            );
        }

        let err = workspace
            .apply_env_updates(
                "dev",
                &[EnvChange::Set {
                    layer: EnvLayer::Local,
                    key: "TOKEN".to_string(),
                    value: "line1\nline2".to_string(),
                }],
            )
            .unwrap_err();
        assert!(matches!(err, WorkspaceError::InvalidEnvEntry(_)));
        assert!(!workspace.environment_path("dev", EnvLayer::Local).exists());
    }

    #[test]
    fn validate_environment_name_accepts_valid_names_and_rejects_unsafe_ones() {
        for valid in ["local", "dev", "staging-1", "prod copy", "qa_v2.0"] {
            assert!(
                validate_environment_name(valid).is_ok(),
                "expected {valid:?} to be valid"
            );
        }
        for invalid in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            ".hidden",
            "dev.",
            "dev ",
            "dev.local",
            "dev.LOCAL",
            "CON",
            "nul",
            "COM1",
            "bad:name",
        ] {
            assert!(
                matches!(
                    validate_environment_name(invalid),
                    Err(WorkspaceError::InvalidId(_))
                ),
                "expected InvalidId for {invalid:?}"
            );
        }
    }

    #[test]
    fn environment_crud_rejects_invalid_names_consistently() {
        let (_dir, workspace) = temp_workspace();
        workspace.create_environment("dev").unwrap();

        for bad in ["a/b", "../x", "dev.local", "CON"] {
            assert!(matches!(
                workspace.create_environment(bad),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.save_environment(bad, &[]),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.apply_env_updates(bad, &[]),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.rename_environment("dev", bad),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.rename_environment(bad, "qa"),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.duplicate_environment(bad, "copy"),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.delete_environment(bad),
                Err(WorkspaceError::InvalidId(_))
            ));
            assert!(matches!(
                workspace.load_environment(bad),
                Err(WorkspaceError::EnvironmentNotFound(_))
            ));
            assert!(matches!(
                workspace.load_environment_layers(bad),
                Err(WorkspaceError::EnvironmentNotFound(_))
            ));
        }
    }
}
