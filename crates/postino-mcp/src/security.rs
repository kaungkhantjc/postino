//! Workspace root and path confinement validation for MCP tool calls.
//!
//! Every MCP tool accepts an absolute `workspace_root` path. This module ensures the root is a
//! real, non-root directory and that every resolved relative path stays confined inside the
//! canonical workspace root (blocking `..` traversal and symlink escapes on Unix and Windows).

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::McpServerError;

/// Validates `path` as a Postino workspace root and returns its canonicalized path.
///
/// Rejects relative paths, missing paths, non-directories, and filesystem roots (such as `/` or
/// `C:\`). Uses [`dunce::canonicalize`] so Windows paths avoid verbatim `\\?\` prefixes where
/// possible.
pub fn validate_workspace_root(path: impl AsRef<Path>) -> Result<PathBuf, McpServerError> {
    let raw = path.as_ref();
    if raw.as_os_str().is_empty() || !raw.is_absolute() {
        return Err(McpServerError::InvalidWorkspaceRoot(format!(
            "{} must be an absolute directory path",
            raw.display()
        )));
    }
    let metadata = fs::metadata(raw).map_err(|_| {
        McpServerError::InvalidWorkspaceRoot(format!("{} does not exist", raw.display()))
    })?;
    if !metadata.is_dir() {
        return Err(McpServerError::InvalidWorkspaceRoot(format!(
            "{} is not a directory",
            raw.display()
        )));
    }
    let canonical = dunce::canonicalize(raw).map_err(|source| McpServerError::Io {
        path: raw.to_path_buf(),
        source,
    })?;
    if canonical.parent().is_none() {
        return Err(McpServerError::InvalidWorkspaceRoot(format!(
            "{} cannot be a filesystem root",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Resolves `relative_path` under `canonical_root` and verifies the target stays inside
/// `canonical_root`, rejecting traversal components and symlink escapes.
///
/// `canonical_root` should come from [`validate_workspace_root`]. Both existing targets and
/// not-yet-created targets (whose existing ancestor chain is checked) are supported.
pub fn resolve_within_workspace(
    canonical_root: &Path,
    relative_path: &str,
) -> Result<PathBuf, McpServerError> {
    if relative_path.is_empty() {
        return Err(McpServerError::PathOutsideWorkspace(
            "relative path cannot be empty".to_string(),
        ));
    }
    let rel = Path::new(relative_path);
    for component in rel.components() {
        match component {
            Component::Normal(_) => {}
            _ => {
                return Err(McpServerError::PathOutsideWorkspace(
                    relative_path.to_string(),
                ));
            }
        }
    }

    let candidate = canonical_root.join(rel);
    if candidate.exists() {
        let canonical_target =
            dunce::canonicalize(&candidate).map_err(|source| McpServerError::Io {
                path: candidate.clone(),
                source,
            })?;
        if !canonical_target.starts_with(canonical_root) {
            return Err(McpServerError::PathOutsideWorkspace(
                relative_path.to_string(),
            ));
        }
        return Ok(canonical_target);
    }

    // Reject dangling symlinks at the target path itself.
    if fs::symlink_metadata(&candidate).is_ok() {
        return Err(McpServerError::PathOutsideWorkspace(
            relative_path.to_string(),
        ));
    }

    // For a path that does not exist yet, verify its deepest existing ancestor resolves inside
    // `canonical_root` (blocks creating files through a symlinked directory pointing outside).
    let mut existing = candidate.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(McpServerError::PathOutsideWorkspace(
                relative_path.to_string(),
            ));
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err(McpServerError::PathOutsideWorkspace(
                relative_path.to_string(),
            ));
        };
        existing = parent;
    }

    let canonical_ancestor =
        dunce::canonicalize(existing).map_err(|source| McpServerError::Io {
            path: existing.to_path_buf(),
            source,
        })?;
    if !canonical_ancestor.starts_with(canonical_root) {
        return Err(McpServerError::PathOutsideWorkspace(
            relative_path.to_string(),
        ));
    }

    let mut resolved = canonical_ancestor;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn validate_workspace_root_rejects_relative_missing_file_and_fs_root() {
        assert!(matches!(
            validate_workspace_root("relative/path"),
            Err(McpServerError::InvalidWorkspaceRoot(_))
        ));
        assert!(matches!(
            validate_workspace_root(""),
            Err(McpServerError::InvalidWorkspaceRoot(_))
        ));

        let temp = tempfile::tempdir().expect("temp dir");
        let missing = temp.path().join("does-not-exist");
        assert!(matches!(
            validate_workspace_root(&missing),
            Err(McpServerError::InvalidWorkspaceRoot(_))
        ));

        let file = temp.path().join("file.txt");
        fs::write(&file, "hi").expect("write file");
        assert!(matches!(
            validate_workspace_root(&file),
            Err(McpServerError::InvalidWorkspaceRoot(_))
        ));

        let fs_root = temp.path().ancestors().last().expect("fs root");
        assert!(matches!(
            validate_workspace_root(fs_root),
            Err(McpServerError::InvalidWorkspaceRoot(_))
        ));
    }

    #[test]
    fn validate_workspace_root_accepts_and_canonicalizes_existing_dir() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = validate_workspace_root(temp.path()).expect("valid root");
        assert!(root.is_absolute());
        assert!(root.is_dir());
    }

    #[test]
    fn resolve_within_workspace_allows_nested_and_new_paths_and_blocks_traversal() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = validate_workspace_root(temp.path()).expect("valid root");
        fs::create_dir_all(root.join("auth")).expect("mkdir");
        fs::write(root.join("auth/login.postino"), "GET https://example.com\n").expect("write");

        let existing = resolve_within_workspace(&root, "auth/login.postino").expect("existing");
        assert!(existing.starts_with(&root));

        let future = resolve_within_workspace(&root, "auth/sub/new.postino").expect("future");
        assert!(future.starts_with(&root));

        let hidden = resolve_within_workspace(&root, ".postino/project.toml").expect("hidden");
        assert!(hidden.starts_with(&root));

        for bad in ["", "../escape", "auth/../../escape", "./auth/login.postino"] {
            assert!(
                matches!(
                    resolve_within_workspace(&root, bad),
                    Err(McpServerError::PathOutsideWorkspace(_))
                ),
                "expected PathOutsideWorkspace for {bad:?}"
            );
        }

        let abs = root.to_string_lossy().into_owned();
        assert!(matches!(
            resolve_within_workspace(&root, &abs),
            Err(McpServerError::PathOutsideWorkspace(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_within_workspace_blocks_symlink_escape() {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir().expect("outside");
        let workspace = tempfile::tempdir().expect("workspace");
        let root = validate_workspace_root(workspace.path()).expect("root");
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "top-secret").expect("write");

        symlink(&secret, root.join("link.postino")).expect("file symlink");
        symlink(outside.path(), root.join("linked_dir")).expect("dir symlink");

        assert!(matches!(
            resolve_within_workspace(&root, "link.postino"),
            Err(McpServerError::PathOutsideWorkspace(_))
        ));
        assert!(matches!(
            resolve_within_workspace(&root, "linked_dir/new.postino"),
            Err(McpServerError::PathOutsideWorkspace(_))
        ));
    }
}
