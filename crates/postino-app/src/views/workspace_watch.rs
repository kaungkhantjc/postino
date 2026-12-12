//! Watches the open workspace folder for external filesystem changes (such as MCP tools,
//! editors, or `git` commands) and triggers debounced, selective reloads of the sidebar tree,
//! collection caches, environments, OAuth profiles, and open tabs.
//!
//! Unlike [`super::git::watch::GitWatcher`], this watcher runs for every open workspace regardless
//! of whether the folder is a git repository. While nothing changes on disk, nothing runs: the
//! `notify` thread blocks in the OS and the GPUI task waits on the channel.

use std::path::{Component, Path};
use std::time::Duration;

use gpui_kit::prelude::*;
use gpui_kit::*;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecursiveMode, Watcher};

use super::root::AppView;

/// Quiet window before applying a burst of filesystem events. Atomic saves (`NamedTempFile::persist`)
/// emit create + modify + rename/remove sequences; one debounced pass covers the whole burst.
pub(crate) const DEBOUNCE: Duration = Duration::from_millis(300);

/// Skipped dependency/build folders matching `postino-workspace/src/scan.rs`.
const SKIPPED_FOLDERS: [&str; 2] = ["target", "node_modules"];

/// Which parts of the workspace need to be reloaded after a debounced batch of events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WatchBatch {
    /// Sidebar tree and open request tabs (`.postino` files or folder structure changes).
    pub tree: bool,
    /// Cached `.collection.postino` settings and open collection tabs.
    pub collections: bool,
    /// Environment list, active environment variables, and open environment tabs.
    pub environments: bool,
    /// Workspace configuration (`.postino/project.toml`: OAuth profiles, environment order/colors).
    pub project: bool,
}

impl WatchBatch {
    /// Whether no workspace reload work is needed.
    pub(crate) fn is_empty(self) -> bool {
        !self.tree && !self.collections && !self.environments && !self.project
    }

    /// Merges `other` into `self` (logical OR of every flag).
    pub(crate) fn merge(&mut self, other: Self) {
        self.tree |= other.tree;
        self.collections |= other.collections;
        self.environments |= other.environments;
        self.project |= other.project;
    }
}

/// The live recursive workspace watcher and its debouncing task. Dropping it stops both.
pub(crate) struct WorkspaceWatcher {
    _watcher: notify::RecommendedWatcher,
    _task: Task<()>,
}

impl AppView {
    /// Starts watching the open workspace folder for external changes, replacing any previous
    /// watcher. Stops watching when no workspace is open. A watcher that cannot start is logged
    /// and manual refresh (`reload_workspace_from_disk`) keeps working.
    pub(crate) fn watch_workspace(&mut self, cx: &mut Context<Self>) {
        self.workspace_watcher = None;
        let Some(workspace) = self.state.workspace.as_ref() else {
            return;
        };
        let workspace_root = workspace.root().to_path_buf();
        let filter_root = workspace_root.clone();
        let (sender, receiver) = async_channel::unbounded::<WatchBatch>();
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            if let Ok(event) = result {
                let batch = classify_event(&filter_root, &event);
                if !batch.is_empty() {
                    let _ = sender.try_send(batch);
                }
            }
        });
        let mut watcher = match watcher {
            Ok(watcher) => watcher,
            Err(error) => {
                log::warn!("cannot watch the workspace for external changes: {error}");
                return;
            }
        };
        if let Err(error) = watcher.watch(&workspace_root, RecursiveMode::Recursive) {
            log::warn!("cannot watch the workspace for external changes: {error}");
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            while let Ok(mut batch) = receiver.recv().await {
                // Coalesce bursts (e.g. atomic temp-file writes or multi-file MCP edits).
                loop {
                    cx.background_executor().timer(DEBOUNCE).await;
                    let mut drained = false;
                    while let Ok(next) = receiver.try_recv() {
                        batch.merge(next);
                        drained = true;
                    }
                    if !drained {
                        break;
                    }
                }
                if this
                    .update(cx, |view, cx| view.apply_workspace_watch_batch(batch, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        self.workspace_watcher = Some(WorkspaceWatcher {
            _watcher: watcher,
            _task: task,
        });
    }
}

/// Classifies a `notify::Event` relative to `workspace_root` into a [`WatchBatch`].
pub(crate) fn classify_event(workspace_root: &Path, event: &Event) -> WatchBatch {
    if !is_relevant_event_kind(&event.kind) {
        return WatchBatch::default();
    }
    let mut batch = WatchBatch::default();
    for path in &event.paths {
        batch.merge(classify_path(workspace_root, path, &event.kind));
    }
    batch
}

/// Whether `kind` represents a filesystem mutation (create, modify, rename, or remove).
fn is_relevant_event_kind(kind: &EventKind) -> bool {
    !matches!(kind, EventKind::Access(_) | EventKind::Other)
}

/// Classifies one changed `path` under `workspace_root`.
pub(crate) fn classify_path(workspace_root: &Path, path: &Path, kind: &EventKind) -> WatchBatch {
    let relative = path.strip_prefix(workspace_root).unwrap_or(path);
    let segments: Vec<&str> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    let Some((&first, rest)) = segments.split_first() else {
        return WatchBatch::default();
    };
    let Some(&file_name) = segments.last() else {
        return WatchBatch::default();
    };

    if is_temp_file_name(file_name) {
        return WatchBatch::default();
    }

    // `.postino/project.toml` is watched (OAuth profiles + environment order/colors), while
    // `.postino/runs/` (load test history) and other internal files are ignored.
    if first == ".postino" {
        if rest == ["project.toml"] {
            return WatchBatch {
                project: true,
                environments: true,
                ..WatchBatch::default()
            };
        }
        return WatchBatch::default();
    }

    // Ignore `.git`, `target`, `node_modules`, and any other hidden directory/file except
    // `.collection.postino`.
    for (index, &segment) in segments.iter().enumerate() {
        let is_last = index + 1 == segments.len();
        if segment == ".git" || SKIPPED_FOLDERS.contains(&segment) {
            return WatchBatch::default();
        }
        if segment.starts_with('.')
            && !(is_last && segment == postino_workspace::COLLECTION_FILE && segments.len() > 1)
        {
            return WatchBatch::default();
        }
    }

    // Top-level `environments/` holds `.env` and `.local.env` files.
    if first == "environments" {
        if rest.is_empty() || file_name.ends_with(".env") {
            return WatchBatch {
                environments: true,
                ..WatchBatch::default()
            };
        }
        return WatchBatch::default();
    }

    // `.collection.postino` inside a collection subfolder.
    if file_name == postino_workspace::COLLECTION_FILE && segments.len() > 1 {
        return WatchBatch {
            tree: true,
            collections: true,
            ..WatchBatch::default()
        };
    }

    // `.postino` request file.
    if file_name.ends_with(".postino") {
        return WatchBatch {
            tree: true,
            ..WatchBatch::default()
        };
    }

    // Folder create, rename, or delete events (cross-platform: `notify` may emit `Modify(Name)`
    // or `Create(Any)`/`Remove(Any)` without distinguishing folders from extensionless files).
    if is_folder_structure_event(kind, file_name) {
        return WatchBatch {
            tree: true,
            collections: true,
            ..WatchBatch::default()
        };
    }

    WatchBatch::default()
}

/// Whether `name` looks like an atomic-write temporary file (`tempfile::NamedTempFile` uses
/// `.tmpXXXXXX`), editor swap file, or lock file.
fn is_temp_file_name(name: &str) -> bool {
    name.starts_with(".tmp")
        || name.ends_with(".tmp")
        || name.ends_with(".swp")
        || name.ends_with(".swo")
        || name.ends_with(".lock")
        || name.ends_with('~')
        || (name.starts_with('#') && name.ends_with('#'))
}

/// Whether `kind` + `file_name` could represent a collection folder being created, renamed, or
/// removed.
fn is_folder_structure_event(kind: &EventKind, file_name: &str) -> bool {
    if matches!(
        kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
    ) {
        return true;
    }
    let has_extension = file_name.contains('.');
    !has_extension
        && matches!(
            kind,
            EventKind::Create(CreateKind::Any | CreateKind::Other)
                | EventKind::Remove(RemoveKind::Any | RemoveKind::Other)
                | EventKind::Modify(ModifyKind::Name(_))
                | EventKind::Any
        )
}

#[cfg(test)]
mod tests {
    use super::{WatchBatch, classify_event, classify_path};
    use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind, RenameMode};
    use notify::{Event, EventKind};
    use std::path::Path;

    #[test]
    fn watches_project_toml_but_ignores_postino_runs() {
        let root = Path::new("/ws");
        let modify = EventKind::Modify(ModifyKind::Any);

        let project = classify_path(root, Path::new("/ws/.postino/project.toml"), &modify);
        assert!(project.project);
        assert!(project.environments);
        assert!(!project.tree);

        assert!(classify_path(root, Path::new("/ws/.postino/runs/0001.json"), &modify).is_empty());
        assert!(
            classify_path(
                root,
                Path::new("/ws/.postino/runs/0001.samples.csv.gz"),
                &modify
            )
            .is_empty()
        );
        assert!(classify_path(root, Path::new("/ws/.postino/other.txt"), &modify).is_empty());
    }

    #[test]
    fn ignores_git_target_node_modules_hidden_and_temp_files() {
        let root = Path::new("/ws");
        let modify = EventKind::Modify(ModifyKind::Any);

        for ignored in [
            "/ws/.git/index",
            "/ws/.git/HEAD",
            "/ws/target/debug/app",
            "/ws/node_modules/pkg/index.js",
            "/ws/.vscode/settings.json",
            "/ws/api/.tmpAbCdEf",
            "/ws/environments/.tmp12345",
            "/ws/api/login.postino.swp",
            "/ws/api/login.postino~",
            "/ws/api/readme.md",
            "/ws/.collection.postino",
        ] {
            let batch = classify_path(root, Path::new(ignored), &modify);
            assert!(
                batch.is_empty(),
                "expected {ignored} to be ignored, got {batch:?}"
            );
        }
    }

    #[test]
    fn classifies_requests_collections_environments_and_folders() {
        let root = Path::new("/ws");
        let modify = EventKind::Modify(ModifyKind::Any);
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Any));
        let create_folder = EventKind::Create(CreateKind::Folder);
        let remove_any = EventKind::Remove(RemoveKind::Any);

        let req = classify_path(root, Path::new("/ws/auth/login.postino"), &modify);
        assert_eq!(
            req,
            WatchBatch {
                tree: true,
                collections: false,
                environments: false,
                project: false,
            }
        );

        let col = classify_path(root, Path::new("/ws/auth/.collection.postino"), &modify);
        assert_eq!(
            col,
            WatchBatch {
                tree: true,
                collections: true,
                environments: false,
                project: false,
            }
        );

        for env_path in ["/ws/environments/dev.env", "/ws/environments/dev.local.env"] {
            let env = classify_path(root, Path::new(env_path), &modify);
            assert_eq!(
                env,
                WatchBatch {
                    tree: false,
                    collections: false,
                    environments: true,
                    project: false,
                }
            );
        }

        // Folder create, rename, and delete trigger tree + collections reload.
        for kind in [&create_folder, &rename, &remove_any] {
            let folder = classify_path(root, Path::new("/ws/auth"), kind);
            assert!(folder.tree && folder.collections, "kind {kind:?}");
        }
    }

    #[test]
    fn ignores_access_events_and_merges_multi_path_events() {
        let root = Path::new("/ws");
        let access = Event::new(EventKind::Access(AccessKind::Any))
            .add_path(Path::new("/ws/auth/login.postino").to_path_buf());
        assert!(classify_event(root, &access).is_empty());

        let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(Path::new("/ws/environments/.tmp12345").to_path_buf())
            .add_path(Path::new("/ws/environments/dev.local.env").to_path_buf());
        let batch = classify_event(root, &rename);
        assert!(batch.environments);
        assert!(!batch.tree);
    }

    #[test]
    fn watch_batch_merge_combines_flags() {
        let mut a = WatchBatch {
            tree: true,
            ..WatchBatch::default()
        };
        let b = WatchBatch {
            environments: true,
            project: true,
            ..WatchBatch::default()
        };
        a.merge(b);
        assert!(a.tree && a.environments && a.project && !a.collections);
    }
}
