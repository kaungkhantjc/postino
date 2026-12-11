//! `:name` path variable parsing and syncing for request URLs.

use std::ops::Range;

use crate::interpolate::variable_spans;
use crate::key_value::KeyValue;

/// A `:name` path variable found in the path portion of a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSpan {
    /// Byte range of `:name` in the URL, including the leading `:`.
    pub range: Range<usize>,
    /// The variable name without the leading `:`.
    pub name: String,
}

/// Finds every `:name` path variable in the path portion of `url`, in order of appearance.
///
/// Only the path portion (starting at the first `/` after any `scheme://`, or the first `/` when
/// there is no scheme, and ending before `?` or `#`) is scanned, so scheme colons, authority
/// ports (`localhost:8080/users/:id`) and query/fragment values (`?next=:foo`) are ignored.
/// `{{ }}` markers are skipped so colons inside template expressions never match.
#[must_use]
pub fn path_spans(url: &str) -> Vec<PathSpan> {
    let var_ranges: Vec<Range<usize>> = variable_spans(url)
        .into_iter()
        .map(|span| span.range)
        .collect();
    let skip_var = |pos: usize| -> Option<usize> {
        var_ranges
            .iter()
            .find(|range| range.start <= pos && pos < range.end)
            .map(|range| range.end)
    };

    let bytes = url.as_bytes();
    let mut path_start = None;
    let mut path_end = bytes.len();
    let mut i = 0;

    while i < bytes.len() {
        if let Some(end) = skip_var(i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'?' | b'#' => {
                path_end = i;
                break;
            }
            b':' if path_start.is_none() && url[i..].starts_with("://") => {
                i += 3;
                continue;
            }
            b'/' if path_start.is_none() => {
                path_start = Some(i);
            }
            _ => {}
        }
        i += 1;
    }

    let Some(start) = path_start else {
        return Vec::new();
    };

    let mut spans = Vec::new();
    let mut pos = start;
    while pos < path_end {
        if let Some(end) = skip_var(pos) {
            pos = end;
            continue;
        }
        if bytes[pos] == b'/' && pos + 2 < path_end && bytes[pos + 1] == b':' {
            let var_start = pos + 1;
            if skip_var(var_start).is_none() {
                let name_start = pos + 2;
                let first = bytes[name_start];
                if first.is_ascii_alphabetic() || first == b'_' {
                    let mut name_end = name_start + 1;
                    while name_end < path_end
                        && skip_var(name_end).is_none()
                        && (bytes[name_end].is_ascii_alphanumeric()
                            || bytes[name_end] == b'_'
                            || bytes[name_end] == b'-')
                    {
                        name_end += 1;
                    }
                    spans.push(PathSpan {
                        range: var_start..name_end,
                        name: url[name_start..name_end].to_string(),
                    });
                    pos = name_end;
                    continue;
                }
            }
        }
        pos += 1;
    }

    spans
}

/// Synchronizes `existing` path variables against the `:name` placeholders in `url`.
///
/// Keeps each unique variable once in order of first appearance in `url`, preserving its existing
/// entry (value and enabled state) when present and inserting an empty [`KeyValue`] otherwise.
#[must_use]
pub fn sync_path_params(url: &str, existing: &[KeyValue]) -> Vec<KeyValue> {
    let mut synced = Vec::new();
    for span in path_spans(url) {
        if synced.iter().any(|entry: &KeyValue| entry.key == span.name) {
            continue;
        }
        let entry = existing
            .iter()
            .find(|entry| entry.key == span.name)
            .cloned()
            .unwrap_or_else(|| KeyValue::new(span.name, ""));
        synced.push(entry);
    }
    synced
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn finds_path_variables_after_base_url_or_scheme() {
        let url = "{{base_url}}/api/v3/titles/:type/:id";
        let spans = path_spans(url);
        assert_eq!(
            spans
                .iter()
                .map(|span| (span.name.as_str(), &url[span.range.clone()]))
                .collect::<Vec<_>>(),
            vec![("type", ":type"), ("id", ":id")]
        );
    }

    #[test]
    fn ignores_ports_query_strings_fragments_and_template_markers() {
        let url = "https://localhost:8080/v1/:item_1/sub/:item-2.json?filter=:ignored#sec:also_ignored";
        let spans = path_spans(url);
        assert_eq!(
            spans
                .iter()
                .map(|span| span.name.as_str())
                .collect::<Vec<_>>(),
            vec!["item_1", "item-2"]
        );

        assert!(path_spans("localhost:8080").is_empty());
        assert!(path_spans("https://example.com").is_empty());
        assert!(path_spans("{{base_url}}?a=/:not_a_path").is_empty());
        assert!(path_spans("https://example.com/:").is_empty());
        assert!(path_spans("https://example.com/:8080").is_empty());
        assert!(path_spans("https://example.com/{{a/:b}}/:ok").iter().map(|s| s.name.as_str()).collect::<Vec<_>>() == vec!["ok"]);
    }

    #[test]
    fn sync_path_params_preserves_existing_values_and_drops_removed() {
        let existing = vec![
            KeyValue::new("id", "42"),
            KeyValue::new("old", "gone"),
        ];
        let synced = sync_path_params("{{base_url}}/titles/:type/:id/dup/:id", &existing);
        assert_eq!(
            synced,
            vec![KeyValue::new("type", ""), KeyValue::new("id", "42")]
        );
    }
}
