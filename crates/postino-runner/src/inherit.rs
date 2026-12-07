//! Merging collection settings (`headers`, `vars`, `auth`) onto a request.
//!
//! `collections` is always ordered outermost to innermost.

use postino_core::{Auth, CollectionSettings, KeyValue, Request};

/// Merges enabled collection headers outermost-to-innermost, then `request_headers`.
///
/// An enabled header in a closer collection or in the request replaces any inherited header with
/// the same name (ASCII case-insensitive). Multiple headers with the same name within the same
/// layer are kept. Disabled headers in collections are ignored; disabled headers in the request
/// are preserved as disabled.
pub(crate) fn merge_headers(
    collections: &[CollectionSettings],
    request_headers: &[KeyValue],
) -> Vec<KeyValue> {
    if collections.is_empty() {
        return request_headers.to_vec();
    }
    let mut merged = Vec::new();
    for collection in collections {
        apply_header_layer(&mut merged, &collection.headers, false);
    }
    apply_header_layer(&mut merged, request_headers, true);
    merged
}

/// Applies one header layer over `merged`, replacing any inherited header whose name matches an
/// enabled header in `layer` (ASCII case-insensitive).
fn apply_header_layer(merged: &mut Vec<KeyValue>, layer: &[KeyValue], keep_disabled: bool) {
    merged.retain(|existing| {
        !layer
            .iter()
            .any(|incoming| incoming.enabled && incoming.key.eq_ignore_ascii_case(&existing.key))
    });
    for entry in layer {
        if entry.enabled || keep_disabled {
            merged.push(entry.clone());
        }
    }
}

/// Merges enabled collection variables outermost-to-innermost so the innermost definition wins.
pub(crate) fn merge_vars(collections: &[CollectionSettings]) -> Vec<KeyValue> {
    let mut merged: Vec<KeyValue> = Vec::new();
    for collection in collections {
        for entry in collection.vars.iter().filter(|entry| entry.enabled) {
            match merged.iter_mut().find(|existing| existing.key == entry.key) {
                Some(existing) => existing.value.clone_from(&entry.value),
                None => merged.push(entry.clone()),
            }
        }
    }
    merged
}

/// Resolves the effective [`Auth`] bottom-up: `request_auth`, then innermost to outermost
/// collection, picking the first non-[`Auth::Inherit`] value (or [`Auth::None`] if all inherit).
pub(crate) fn effective_auth(collections: &[CollectionSettings], request_auth: &Auth) -> Auth {
    if *request_auth != Auth::Inherit {
        return request_auth.clone();
    }
    for collection in collections.iter().rev() {
        if collection.auth != Auth::Inherit {
            return collection.auth.clone();
        }
    }
    Auth::None
}

/// Builds a working [`Request`] with effective headers and effective auth from `collections`.
pub(crate) fn effective_request(request: &Request, collections: &[CollectionSettings]) -> Request {
    let mut effective = request.clone();
    effective.headers = merge_headers(collections, &request.headers);
    effective.auth = effective_auth(collections, &request.auth);
    effective
}
