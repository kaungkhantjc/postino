//! Plain Rust application state: everything the app remembers besides what `gpui` itself tracks
//! (focus, layout, animation state, ...). Kept free of `gpui` types so it is unit-tested without
//! a window. `views/` wraps this in `gpui`
//! entities and renders it.

pub mod about;
pub mod auth_edit;
pub mod collection_edit;
pub mod completion;
pub mod config;
pub mod console;
pub mod debug_open;
pub mod define_variable;
pub mod diff_view;
pub mod edit_history;
pub mod env_color;
pub mod env_edit;
pub mod env_panel;
pub mod format;
pub mod git;
pub mod git_branches;
pub mod git_diff;
pub mod git_log;
pub mod git_sync;
pub mod header_completion;
pub mod import_destination;
pub mod js_symbols;
pub mod json_pretty;
pub mod launch;
pub mod launcher;
pub mod load_panel;
pub mod load_report;
pub mod load_results;
pub mod load_test;
pub mod locale;
pub mod navigation;
pub mod new_workspace;
pub mod oauth;
pub mod oauth_sign_in;
pub use telaio_app::number;
pub mod open_queue;
pub mod openapi_import;
pub mod palette;
pub mod request_edit;
pub mod response_render;
pub mod run_log;
pub mod script_completion;
pub mod script_heuristics;
pub mod send_preview;
pub mod settings;
pub mod shortcuts;
pub mod sidebar_filter;
mod tabs;
pub mod tree_drop;
pub mod tree_expansion;
pub mod tree_selection;
pub mod ui_tabs;
pub mod update;
pub mod variable_completion;
pub mod variable_hint;
pub mod welcome;
pub mod whats_new;
pub mod window;
pub mod workspace_log;

pub use tabs::{CloseScope, ExternalChange, TabKind, TabsState};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use postino_core::{CollectionSettings, Environment, KeyValue};
use postino_runner::{ScriptEngine, SessionEnv};
use postino_script::ScriptRuntime;
use postino_workspace::{Node, Workspace};

use settings::Settings;

/// Cache key for the active [`ScriptEngine`]: invalidated when the workspace root, configured
/// runtime, or timeout changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptEngineKey {
    workspace_root: Option<PathBuf>,
    runtime: ScriptRuntime,
    timeout_secs: u64,
}

/// Everything the app remembers about the current session.
#[derive(Default)]
pub struct AppState {
    /// The open workspace, `None` until a folder has been opened.
    pub workspace: Option<Workspace>,
    /// The requests currently open as tabs.
    pub tabs: TabsState,
    /// The name of the active environment, `None` for "No environment". Change it with
    /// [`Self::set_active_environment`], which also loads its variables.
    pub active_environment: Option<String>,
    /// The active environment's variables as last read from disk (GitHub #79), empty for "No
    /// environment". Render reads this, never the files. Only [`Self::set_active_environment`]
    /// and [`Self::reload_environment`] change it. An `Arc`, so a clone is O(1).
    pub(crate) environment: Arc<Environment>,
    /// The names the active environment's `.local.env` defines, read with [`Self::environment`],
    /// so the "Will be sent" preview can name the file a value comes from without reading it.
    pub(crate) environment_local_names: Arc<HashSet<String>>,
    /// Environment overrides scripts have set during this session (the second
    /// variable layer in `docs/format.md`). Carried across requests so, for example, a login token a post script sets with
    /// `env.set` is visible to the next request. The MVP never writes this to disk.
    pub session_env: SessionEnv,
    /// The current appearance settings: theme choice and fonts. Loaded once at startup (`main.rs`)
    /// and from then on only changed by the Settings view, which also persists every change to
    /// `settings.toml`.
    pub settings: Settings,
    /// The in-app updater: the downloaded update waiting for a restart, if any.
    pub update: update::UpdateState,
    /// The colors the user chose for the environments (#217), read with the environment list
    /// (`AppView::refresh_environments`), never in render.
    pub env_colors: env_color::EnvColors,
    /// The OAuth 2.0 profiles of the workspace's `project.toml` (#225), sorted by name. Read when
    /// the workspace opens and after Postino writes the file, never in render.
    pub oauth_profiles: Arc<Vec<postino_core::OAuthProfile>>,
    /// Cached warm [`ScriptEngine`] for the active workspace, runtime, and timeout. Reused across
    /// requests and load tests; dropped immediately when the workspace, runtime, or timeout changes
    /// or when the app exits.
    pub(crate) script_engine_cache: Option<(ScriptEngineKey, Arc<dyn ScriptEngine>)>,
    /// Cached `.collection.postino` settings per folder id (only non-empty entries stored).
    /// Loaded when a workspace opens and updated on save/rename/move/delete; never read from disk
    /// during render.
    pub(crate) collections: HashMap<String, CollectionSettings>,
    /// Monotonic counter bumped whenever `collections` changes, used as a cheap cache key for
    /// `SendPreviewCache`.
    pub(crate) collections_generation: u64,
}

impl AppState {
    /// A state with no workspace open yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the current workspace with `workspace`, already opened (scanned) by the caller.
    ///
    /// Open tabs and the active environment belonged to the previous workspace, so they are
    /// discarded; the session environment is reset too, so a new workspace never sees stale
    /// overrides left over from the last one.
    pub fn set_workspace(&mut self, workspace: Workspace) {
        self.workspace = Some(workspace);
        self.tabs = TabsState::default();
        self.active_environment = None;
        self.environment = Arc::default();
        self.environment_local_names = Arc::default();
        self.session_env = SessionEnv::new();
        self.env_colors = env_color::EnvColors::default();
        self.reload_oauth_profiles();
        self.reload_collections();
        self.refresh_script_engine();
    }

    /// Loads every subfolder's `.collection.postino` into the in-memory cache. Called when a
    /// workspace opens; never called during render.
    pub fn reload_collections(&mut self) {
        let mut loaded = HashMap::new();
        if let Some(workspace) = self.workspace.as_ref() {
            collect_folder_settings(workspace, workspace.tree(), &mut loaded);
        }
        self.collections = loaded;
        self.collections_generation = self.collections_generation.wrapping_add(1);
    }

    /// Updates the cached settings for `folder_id` after saving `.collection.postino`.
    pub fn update_cached_collection(&mut self, folder_id: &str, settings: CollectionSettings) {
        if settings.is_empty() {
            self.collections.remove(folder_id);
        } else {
            self.collections.insert(folder_id.to_string(), settings);
        }
        self.collections_generation = self.collections_generation.wrapping_add(1);
    }

    /// Updates cached collection keys after a folder is renamed or moved.
    pub fn rename_cached_collections(&mut self, old_prefix: &str, new_prefix: &str) {
        let mut changed = false;
        let old_entries: Vec<(String, CollectionSettings)> = self.collections.drain().collect();
        for (id, settings) in old_entries {
            if let Some(rest) = id
                .strip_prefix(old_prefix)
                .filter(|r| r.is_empty() || r.starts_with('/'))
            {
                self.collections
                    .insert(format!("{new_prefix}{rest}"), settings);
                changed = true;
            } else {
                self.collections.insert(id, settings);
            }
        }
        if changed {
            self.collections_generation = self.collections_generation.wrapping_add(1);
        }
    }

    /// Drops cached collection entries under `prefix` after a folder is deleted.
    pub fn remove_cached_collections(&mut self, prefix: &str) {
        let before = self.collections.len();
        self.collections.retain(|id, _| {
            !id.strip_prefix(prefix)
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        });
        if self.collections.len() != before {
            self.collections_generation = self.collections_generation.wrapping_add(1);
        }
    }

    /// Returns the ordered `(folder_id, CollectionSettings)` ancestor chain for `id` (a request
    /// id or folder id), from outermost to innermost, excluding workspace root and `id` itself.
    /// Pure in-memory lookup, safe to call during render.
    pub fn collection_chain(&self, id: &str) -> Vec<(String, CollectionSettings)> {
        let parts: Vec<&str> = id.split('/').collect();
        if parts.len() <= 1 {
            return Vec::new();
        }
        let mut chain = Vec::new();
        let mut folder_id = String::new();
        for segment in &parts[..parts.len() - 1] {
            if !folder_id.is_empty() {
                folder_id.push('/');
            }
            folder_id.push_str(segment);
            if let Some(settings) = self.collections.get(&folder_id) {
                chain.push((folder_id.clone(), settings.clone()));
            }
        }
        chain
    }

    /// Merges enabled collection variables for `id` outermost-to-innermost (innermost wins).
    pub fn collection_vars_for(&self, id: &str) -> Vec<KeyValue> {
        let mut merged: Vec<KeyValue> = Vec::new();
        for (_, settings) in self.collection_chain(id) {
            for entry in settings.vars.into_iter().filter(|entry| entry.enabled) {
                match merged.iter_mut().find(|existing| existing.key == entry.key) {
                    Some(existing) => existing.value = entry.value,
                    None => merged.push(entry),
                }
            }
        }
        merged
    }

    fn script_engine_key(&self) -> ScriptEngineKey {
        ScriptEngineKey {
            workspace_root: self
                .workspace
                .as_ref()
                .map(|workspace| workspace.root().to_path_buf()),
            runtime: self.settings.script_runtime,
            timeout_secs: self.settings.script_timeout_secs,
        }
    }

    /// Drops the cached [`ScriptEngine`] if the workspace, runtime, or timeout changed so an old
    /// warm worker is stopped immediately rather than waiting for the next request.
    pub fn refresh_script_engine(&mut self) {
        let key = self.script_engine_key();
        if self
            .script_engine_cache
            .as_ref()
            .is_some_and(|(cached, _)| *cached != key)
        {
            self.script_engine_cache = None;
        }
    }

    /// Returns the cached [`ScriptEngine`] for the active workspace, runtime, and timeout,
    /// creating and caching one if needed so a warm Bun worker is reused across requests and load
    /// tests.
    pub fn script_engine(&mut self) -> Arc<dyn ScriptEngine> {
        let key = self.script_engine_key();
        if let Some((cached_key, engine)) = &self.script_engine_cache
            && *cached_key == key
        {
            return Arc::clone(engine);
        }
        // Drop any stale engine first so an old worker shuts down before creating a new one.
        self.script_engine_cache = None;
        let engine = postino_script::build_engine(
            key.runtime,
            key.workspace_root.as_deref(),
            Duration::from_secs(key.timeout_secs),
        );
        self.script_engine_cache = Some((key, Arc::clone(&engine)));
        engine
    }

    /// Reads the OAuth profiles from `project.toml` again. A file that cannot be read leaves no
    /// profiles, logged.
    pub fn reload_oauth_profiles(&mut self) {
        let profiles = match self.workspace.as_ref().map(Workspace::load_project) {
            Some(Ok(config)) => config.oauth_profiles(),
            Some(Err(error)) => {
                log::warn!("oauth: cannot read the profiles: {error}");
                Vec::new()
            }
            None => Vec::new(),
        };
        self.oauth_profiles = Arc::new(profiles);
    }

    /// The profile `name` as the tab `tab_id` sees it: its unsaved draft, or the saved one.
    pub fn oauth_profile(&self, tab_id: &str, name: &str) -> Option<postino_core::OAuthProfile> {
        if let Some(draft) = self
            .tabs
            .open_tabs()
            .iter()
            .find(|tab| tab.id == tab_id)
            .and_then(|tab| tab.profile_draft.as_ref())
            .filter(|draft| draft.name == name)
        {
            return Some(draft.clone());
        }
        self.oauth_profiles
            .iter()
            .find(|profile| profile.name == name)
            .cloned()
    }

    /// Makes `name` the active environment (`None` for "No environment") and loads its variables.
    pub fn set_active_environment(&mut self, name: Option<String>) {
        self.active_environment = name;
        self.reload_environment();
    }

    /// Reads the active environment's variables from disk again. Call when its files may have
    /// changed: the environment editor saved, an import wrote one, a request is about to run.
    /// Never from render. A file that cannot be read loads as an empty environment, as it sends.
    pub fn reload_environment(&mut self) {
        let (environment, local_names) =
            match (self.workspace.as_ref(), self.active_environment.as_deref()) {
                (Some(workspace), Some(name)) => {
                    let local_names = workspace
                        .load_environment_layers(name)
                        .ok()
                        .and_then(|layers| layers.local)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|entry| entry.key)
                        .collect();
                    (
                        workspace.load_environment(name).unwrap_or_default(),
                        local_names,
                    )
                }
                _ => (Environment::default(), HashSet::new()),
            };
        self.environment = Arc::new(environment);
        self.environment_local_names = Arc::new(local_names);
    }
}

/// Walks `nodes` recursively, loading every subfolder's `.collection.postino` into `out`.
fn collect_folder_settings(
    workspace: &Workspace,
    nodes: &[Node],
    out: &mut HashMap<String, CollectionSettings>,
) {
    for node in nodes {
        if let Node::Folder(folder) = node {
            match workspace.load_collection(&folder.id) {
                Ok(settings) if !settings.is_empty() => {
                    out.insert(folder.id.clone(), settings);
                }
                Ok(_) => {}
                Err(error) => {
                    log::warn!("collection {}: {error}", folder.id);
                }
            }
            collect_folder_settings(workspace, &folder.children, out);
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn new_state_has_no_workspace_and_no_environment() {
        let state = AppState::new();
        assert!(state.workspace.is_none());
        assert!(state.tabs.open_tabs().is_empty());
        assert!(state.active_environment.is_none());
        assert!(state.session_env.as_slice().is_empty());
    }

    #[test]
    fn set_workspace_resets_tabs_environment_and_session_overrides() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = AppState::new();
        state.active_environment = Some("stale".to_string());
        state.session_env.set("token", "stale");

        state.set_workspace(
            Workspace::open(dir.path()).expect("opening an empty folder never fails"),
        );

        assert!(state.workspace.is_some());
        assert!(state.tabs.open_tabs().is_empty());
        assert!(state.active_environment.is_none());
        assert!(state.environment.variables.is_empty());
        assert!(state.session_env.as_slice().is_empty());
    }

    /// A state with a workspace in a fresh folder whose `dev` environment has `host`.
    fn state_with_dev_environment(dir: &std::path::Path) -> AppState {
        let mut state = AppState::new();
        state.set_workspace(Workspace::open(dir).expect("open"));
        write_dev_environment(dir, "host=a.test\n");
        state
    }

    fn write_dev_environment(dir: &std::path::Path, text: &str) {
        let environments = dir.join("environments");
        std::fs::create_dir_all(&environments).expect("create environments");
        std::fs::write(environments.join("dev.env"), text).expect("write dev.env");
    }

    fn host(state: &AppState) -> Option<String> {
        state
            .environment
            .variables
            .iter()
            .find(|variable| variable.key == "host")
            .map(|variable| variable.value.clone())
    }

    #[test]
    fn setting_the_active_environment_loads_its_variables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = state_with_dev_environment(dir.path());

        state.set_active_environment(Some("dev".to_string()));
        assert_eq!(host(&state).as_deref(), Some("a.test"));

        state.set_active_environment(None);
        assert!(state.environment.variables.is_empty());
    }

    #[test]
    fn the_variables_stay_as_loaded_until_reloaded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = state_with_dev_environment(dir.path());
        state.set_active_environment(Some("dev".to_string()));

        write_dev_environment(dir.path(), "host=b.test\n");
        assert_eq!(host(&state).as_deref(), Some("a.test"));

        state.reload_environment();
        assert_eq!(host(&state).as_deref(), Some("b.test"));
    }

    #[test]
    fn a_missing_environment_loads_as_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = state_with_dev_environment(dir.path());

        state.set_active_environment(Some("gone".to_string()));

        assert_eq!(state.active_environment.as_deref(), Some("gone"));
        assert!(state.environment.variables.is_empty());
    }

    #[test]
    fn set_workspace_drops_the_loaded_variables() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = state_with_dev_environment(dir.path());
        state.set_active_environment(Some("dev".to_string()));

        let other = tempfile::tempdir().expect("tempdir");
        state.set_workspace(Workspace::open(other.path()).expect("open"));

        assert!(state.environment.variables.is_empty());
    }

    #[test]
    fn script_engine_cache_reuses_and_invalidates_on_workspace_runtime_or_timeout_change() {
        let ws1 = tempfile::tempdir().expect("ws1");
        let ws2 = tempfile::tempdir().expect("ws2");
        let mut state = AppState::new();
        state.set_workspace(Workspace::open(ws1.path()).expect("open ws1"));

        let e1 = state.script_engine();
        let e2 = state.script_engine();
        assert!(Arc::ptr_eq(&e1, &e2), "same key must reuse cached engine");

        state.settings.script_timeout_secs = 15;
        state.refresh_script_engine();
        let e3 = state.script_engine();
        assert!(
            !Arc::ptr_eq(&e2, &e3),
            "changing timeout must recreate engine"
        );

        state.settings.script_runtime = ScriptRuntime::Bun;
        state.refresh_script_engine();
        let e4 = state.script_engine();
        let e5 = state.script_engine();
        assert!(
            !Arc::ptr_eq(&e3, &e4),
            "changing runtime must recreate engine"
        );
        assert!(Arc::ptr_eq(&e4, &e5), "Bun engine must stay cached");

        state.set_workspace(Workspace::open(ws2.path()).expect("open ws2"));
        let e6 = state.script_engine();
        assert!(
            !Arc::ptr_eq(&e5, &e6),
            "switching workspace must recreate engine"
        );
    }
}
