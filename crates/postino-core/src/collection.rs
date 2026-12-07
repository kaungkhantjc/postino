//! Collection-level settings stored in a subfolder's `.collection.postino` file.

use crate::auth::Auth;
use crate::key_value::KeyValue;

/// Settings shared by every request inside a collection subfolder (and its nested subfolders).
///
/// Stored in `.collection.postino` inside a collection folder. A collection without an explicit
/// `::: auth` section defaults to [`Auth::Inherit`], passing through the parent collection's
/// authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSettings {
    /// Headers inherited by requests in this collection, in file order.
    pub headers: Vec<KeyValue>,
    /// Collection variables (`::: vars`), in file order.
    pub vars: Vec<KeyValue>,
    /// Collection authorization (`::: auth`). Defaults to [`Auth::Inherit`].
    pub auth: Auth,
    /// Pre-request script (`::: pre`), raw JavaScript. Empty when absent.
    pub pre_script: String,
    /// Post-response script (`::: post`), raw JavaScript. Empty when absent.
    pub post_script: String,
}

impl Default for CollectionSettings {
    fn default() -> Self {
        Self {
            headers: Vec::new(),
            vars: Vec::new(),
            auth: Auth::Inherit,
            pre_script: String::new(),
            post_script: String::new(),
        }
    }
}

impl CollectionSettings {
    /// Whether this collection has no settings to store: no headers, no variables, no scripts,
    /// and [`Auth::Inherit`] authorization.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
            && self.vars.is_empty()
            && self.auth == Auth::Inherit
            && self.pre_script.is_empty()
            && self.post_script.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn default_collection_settings_inherit_auth_and_are_empty() {
        let settings = CollectionSettings::default();
        assert_eq!(settings.auth, Auth::Inherit);
        assert!(settings.is_empty());
    }

    #[test]
    fn any_non_default_field_makes_collection_settings_non_empty() {
        let with_header = CollectionSettings {
            headers: vec![KeyValue::new("X-Team", "core")],
            ..CollectionSettings::default()
        };
        assert!(!with_header.is_empty());

        let with_var = CollectionSettings {
            vars: vec![KeyValue::new("version", "v2")],
            ..CollectionSettings::default()
        };
        assert!(!with_var.is_empty());

        let with_none_auth = CollectionSettings {
            auth: Auth::None,
            ..CollectionSettings::default()
        };
        assert!(!with_none_auth.is_empty());

        let with_pre = CollectionSettings {
            pre_script: "log('hi');".to_string(),
            ..CollectionSettings::default()
        };
        assert!(!with_pre.is_empty());

        let with_post = CollectionSettings {
            post_script: "log('done');".to_string(),
            ..CollectionSettings::default()
        };
        assert!(!with_post.is_empty());
    }
}
