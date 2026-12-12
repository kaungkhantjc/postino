//! Pure Rust state for the Collection Settings editor tab (`TabKind::Collection`) and helpers
//! for displaying inherited headers and authorization in the request editor.

use postino_core::{Auth, CollectionSettings, KeyValue};
use rust_i18n::t;

/// The id of the document tab editing the collection settings of `folder_id`. Prefixed so it
/// can never collide with a request id, environment tab id, or load test id.
pub fn tab_id(folder_id: &str) -> String {
    format!("collection:{folder_id}")
}

/// The label of the document tab editing `folder_id`: the folder's own name.
pub fn tab_label(folder_id: &str) -> String {
    let name = folder_id.rsplit('/').next().unwrap_or(folder_id);
    t!("collection.tab_label", name = name).into_owned()
}

/// The workspace-relative path shown in the status bar and unsaved prompt for `folder_id`.
pub fn status_path(folder_id: &str) -> String {
    format!("{folder_id}/{}", postino_workspace::COLLECTION_FILE)
}

/// Which sub-tab of the Collection Settings editor is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CollectionTab {
    /// Inherited headers.
    #[default]
    Headers,
    /// Collection variables (`::: vars`).
    Vars,
    /// Collection authorization (`::: auth`).
    Auth,
    /// Pre-request script (`::: pre`).
    PreScript,
    /// Post-response script (`::: post`).
    PostScript,
}

impl CollectionTab {
    /// All sub-tabs in display order.
    pub const ALL: [CollectionTab; 5] = [
        CollectionTab::Headers,
        CollectionTab::Vars,
        CollectionTab::Auth,
        CollectionTab::PreScript,
        CollectionTab::PostScript,
    ];

    /// The translated label for this sub-tab.
    pub fn label(self) -> String {
        match self {
            CollectionTab::Headers => t!("collection.tab.headers"),
            CollectionTab::Vars => t!("collection.tab.vars"),
            CollectionTab::Auth => t!("collection.tab.auth"),
            CollectionTab::PreScript => t!("collection.scripts.pre"),
            CollectionTab::PostScript => t!("collection.scripts.post"),
        }
        .into_owned()
    }
}

/// Editable state of one open Collection Settings tab.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionEditTab {
    /// Workspace-relative id of the collection folder (never empty).
    pub folder_id: String,
    /// Current edited settings.
    pub settings: CollectionSettings,
    /// Settings as last loaded from or saved to disk, for dirty detection and revert.
    original: CollectionSettings,
    /// Active sub-tab in this editor.
    pub active_tab: CollectionTab,
}

impl CollectionEditTab {
    /// Creates an editor tab for `folder_id` loaded with `settings`.
    pub fn new(folder_id: String, settings: CollectionSettings) -> Self {
        Self {
            folder_id,
            original: settings.clone(),
            settings,
            active_tab: CollectionTab::Headers,
        }
    }

    /// Whether the edited settings differ from what is on disk.
    pub fn is_dirty(&self) -> bool {
        self.settings != self.original
    }

    /// The settings as last loaded from or saved to disk.
    pub fn saved_settings(&self) -> &CollectionSettings {
        &self.original
    }

    /// Records the current settings as saved on disk.
    pub fn mark_saved(&mut self) {
        self.original = self.settings.clone();
    }

    /// Discards unsaved edits, restoring what was last loaded or saved.
    pub fn revert(&mut self) {
        self.settings = self.original.clone();
    }
}

/// Resolves what [`Auth::Inherit`] evaluates to given an ancestor `chain` (ordered outermost to
/// innermost), returning `(folder_id, &Auth)` of the innermost ancestor with a non-`Inherit`
/// auth, or `None` when every ancestor also inherits (meaning effective auth is `Auth::None`).
pub fn resolve_inherited_auth(chain: &[(String, CollectionSettings)]) -> Option<(&str, &Auth)> {
    for (folder_id, settings) in chain.iter().rev() {
        if settings.auth != Auth::Inherit {
            return Some((folder_id.as_str(), &settings.auth));
        }
    }
    None
}

/// One header inherited from an enclosing collection, for read-only display in the Headers tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritedHeader {
    /// Header name.
    pub key: String,
    /// Header value.
    pub value: String,
    /// Folder id of the collection that defined this effective header.
    pub source_folder: String,
    /// Whether an enabled header in the request itself overrides this header (case-insensitive).
    pub overridden: bool,
}

/// Computes the effective enabled headers inherited from `chain` (outermost to innermost), marking
/// each as `overridden` when an enabled header in `request_headers` has the same name
/// (ASCII case-insensitive).
pub fn inherited_headers(
    chain: &[(String, CollectionSettings)],
    request_headers: &[KeyValue],
) -> Vec<InheritedHeader> {
    let mut merged: Vec<(String, String, String)> = Vec::new();
    for (folder_id, settings) in chain {
        merged.retain(|(existing_key, _, _)| {
            !settings
                .headers
                .iter()
                .any(|incoming| incoming.enabled && incoming.key.eq_ignore_ascii_case(existing_key))
        });
        for header in settings.headers.iter().filter(|entry| entry.enabled) {
            merged.push((header.key.clone(), header.value.clone(), folder_id.clone()));
        }
    }
    merged
        .into_iter()
        .map(|(key, value, source_folder)| {
            let overridden = request_headers
                .iter()
                .any(|req| req.enabled && req.key.eq_ignore_ascii_case(&key));
            InheritedHeader {
                key,
                value,
                source_folder,
                overridden,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtabs_have_five_entries_in_order() {
        assert_eq!(
            CollectionTab::ALL,
            [
                CollectionTab::Headers,
                CollectionTab::Vars,
                CollectionTab::Auth,
                CollectionTab::PreScript,
                CollectionTab::PostScript,
            ]
        );
        assert_eq!(CollectionTab::PreScript.label(), "Pre-request");
        assert_eq!(CollectionTab::PostScript.label(), "Post-response");
    }

    #[test]
    fn dirty_state_tracks_edits_and_revert() {
        let mut tab = CollectionEditTab::new("api".to_string(), CollectionSettings::default());
        assert!(!tab.is_dirty());
        tab.settings.pre_script = "vars.set('a', '1');".to_string();
        assert!(tab.is_dirty());
        tab.revert();
        assert!(!tab.is_dirty());
    }
}
