//! The `.collection.postino` collection settings file format: parser and serializer.
//!
//! A `.collection.postino` file lives inside a collection subfolder and holds settings shared by
//! every request beneath it: an optional top header block, `::: vars`, `::: auth <type>`,
//! `::: pre`, and `::: post`. Unlike a `.postino` request file, it has no request line, and an
//! omitted `::: auth` section defaults to [`postino_core::Auth::Inherit`].

use postino_core::CollectionSettings;

use crate::format::{
    ParseError, ParseErrorKind, SECTION_PREFIX, build_auth_section, escape_line,
    format_query_or_form_line, join_content, parse_auth_section, parse_header_line,
    parse_key_value_lines, require_no_argument, skip_blank, split_kind_argument, split_raw,
    trim_trailing_blank, write_header_line,
};

/// Parses the text of a `.collection.postino` file into a [`CollectionSettings`].
///
/// Both `\n` and `\r\n` line endings are accepted. An empty or whitespace-only file parses as
/// [`CollectionSettings::default`].
pub fn parse(text: &str) -> Result<CollectionSettings, ParseError> {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut index = skip_blank(&lines, 0);
    let mut headers = Vec::new();
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            break;
        }
        if line.starts_with(SECTION_PREFIX) {
            break;
        }
        headers.push(parse_header_line(line, index + 1)?);
        index += 1;
    }

    let mut settings = CollectionSettings {
        headers,
        ..CollectionSettings::default()
    };
    let mut seen_kinds: Vec<String> = Vec::new();

    loop {
        index = skip_blank(&lines, index);
        if index >= lines.len() {
            break;
        }
        let line = lines[index];
        if !line.starts_with(SECTION_PREFIX) {
            return Err(ParseError {
                line: index + 1,
                kind: ParseErrorKind::ExpectedSection(line.to_string()),
            });
        }
        let marker_line = index + 1;
        let (kind, argument) = split_kind_argument(&line[SECTION_PREFIX.len()..]);
        if !matches!(kind, "vars" | "auth" | "pre" | "post") {
            return Err(ParseError {
                line: marker_line,
                kind: ParseErrorKind::UnknownSection(kind.to_string()),
            });
        }
        if seen_kinds.iter().any(|seen| seen == kind) {
            return Err(ParseError {
                line: marker_line,
                kind: ParseErrorKind::DuplicatedSection(kind.to_string()),
            });
        }
        seen_kinds.push(kind.to_string());
        index += 1;

        let content_start = index;
        while index < lines.len() && !lines[index].starts_with(SECTION_PREFIX) {
            index += 1;
        }
        let content = trim_trailing_blank(&lines[content_start..index]);

        match kind {
            "vars" => {
                require_no_argument(kind, argument, marker_line)?;
                settings.vars = parse_key_value_lines(content);
            }
            "auth" => {
                settings.auth = parse_auth_section(argument, content, marker_line)?;
            }
            "pre" => {
                require_no_argument(kind, argument, marker_line)?;
                settings.pre_script = join_content(content);
            }
            "post" => {
                require_no_argument(kind, argument, marker_line)?;
                settings.post_script = join_content(content);
            }
            _ => unreachable!("kind was validated to be one of the known section kinds"),
        }
    }

    Ok(settings)
}

/// Serializes a [`CollectionSettings`] into canonical `.collection.postino` text form.
///
/// The output always uses `\n` line endings. Sections are written in the canonical order `vars`,
/// `auth`, `pre`, `post`. [`postino_core::Auth::Inherit`] is omitted because it is the collection
/// default; [`postino_core::Auth::None`] is written as `::: auth none` so an explicit override of
/// inherited auth round-trips. An empty [`CollectionSettings`] serializes to an empty string.
#[must_use]
pub fn serialize(settings: &CollectionSettings) -> String {
    let mut out = String::new();
    for header in &settings.headers {
        write_header_line(&mut out, header);
    }

    let mut sections: Vec<(String, Vec<String>)> = Vec::new();
    if !settings.vars.is_empty() {
        let content = settings
            .vars
            .iter()
            .map(format_query_or_form_line)
            .collect();
        sections.push(("::: vars".to_string(), content));
    }
    if let Some((type_name, content)) = build_auth_section(&settings.auth, true) {
        sections.push((format!("::: auth {type_name}"), content));
    }
    if !settings.pre_script.is_empty() {
        sections.push(("::: pre".to_string(), split_raw(&settings.pre_script)));
    }
    if !settings.post_script.is_empty() {
        sections.push(("::: post".to_string(), split_raw(&settings.post_script)));
    }

    if !sections.is_empty() {
        if !settings.headers.is_empty() {
            out.push('\n');
        }
        for (position, (heading, content)) in sections.iter().enumerate() {
            if position > 0 {
                out.push('\n');
            }
            out.push_str(heading);
            out.push('\n');
            for line in content {
                out.push_str(&escape_line(line));
                out.push('\n');
            }
        }
    }

    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use postino_core::{ApiKeyLocation, Auth, KeyValue};
    use pretty_assertions::assert_eq;

    #[test]
    fn empty_file_parses_to_default_and_serializes_empty() {
        assert_eq!(parse("").expect("empty"), CollectionSettings::default());
        assert_eq!(
            parse("  \n\r\n").expect("whitespace"),
            CollectionSettings::default()
        );
        assert_eq!(serialize(&CollectionSettings::default()), "");
    }

    #[test]
    fn full_collection_settings_round_trip_byte_for_byte() {
        let text = "\
X-Team: platform
# X-Debug: 1

::: vars
apiVersion = v2
# legacy = true

::: auth bearer
token = {{teamToken}}

::: pre
vars.set(\"traceId\", util.uuid());

::: post
test(\"ok\", () => {
  expect(res.status).toBe(200);
});
";
        let settings = parse(text).expect("valid collection file");
        let mut disabled_header = KeyValue::new("X-Debug", "1");
        disabled_header.enabled = false;
        let mut disabled_var = KeyValue::new("legacy", "true");
        disabled_var.enabled = false;
        assert_eq!(
            settings,
            CollectionSettings {
                headers: vec![KeyValue::new("X-Team", "platform"), disabled_header],
                vars: vec![KeyValue::new("apiVersion", "v2"), disabled_var],
                auth: Auth::Bearer {
                    token: "{{teamToken}}".to_string(),
                },
                pre_script: "vars.set(\"traceId\", util.uuid());".to_string(),
                post_script: "test(\"ok\", () => {\n  expect(res.status).toBe(200);\n});"
                    .to_string(),
            }
        );
        assert_eq!(serialize(&settings), text);
    }

    #[test]
    fn headers_only_and_sections_only_have_no_stray_blank_lines() {
        let headers_only = "X-Api: 1\n";
        let parsed = parse(headers_only).expect("headers only");
        assert_eq!(parsed.auth, Auth::Inherit);
        assert_eq!(serialize(&parsed), headers_only);

        let vars_only = "::: vars\nenv = staging\n";
        let parsed = parse(vars_only).expect("vars only");
        assert!(parsed.headers.is_empty());
        assert_eq!(parsed.auth, Auth::Inherit);
        assert_eq!(serialize(&parsed), vars_only);
    }

    #[test]
    fn auth_inherit_is_canonicalized_away_and_auth_none_round_trips() {
        let explicit_inherit = parse("::: auth inherit\n").expect("inherit");
        assert_eq!(explicit_inherit.auth, Auth::Inherit);
        assert!(explicit_inherit.is_empty());
        assert_eq!(serialize(&explicit_inherit), "");

        let explicit_none = "::: auth none\n";
        let parsed_none = parse(explicit_none).expect("none");
        assert_eq!(parsed_none.auth, Auth::None);
        assert!(!parsed_none.is_empty());
        assert_eq!(serialize(&parsed_none), explicit_none);

        let apikey = CollectionSettings {
            auth: Auth::ApiKey {
                name: "X-Key".to_string(),
                value: "secret".to_string(),
                location: ApiKeyLocation::Query,
            },
            ..CollectionSettings::default()
        };
        assert_eq!(parse(&serialize(&apikey)).expect("round trip"), apikey);
    }

    #[test]
    fn crlf_and_escaped_section_markers_round_trip() {
        let crlf = "X-App: demo\r\n\r\n::: pre\r\n\\::: not a section\r\n";
        let parsed = parse(crlf).expect("valid crlf");
        assert_eq!(parsed.pre_script, "::: not a section");
        assert_eq!(
            serialize(&parsed),
            "X-App: demo\n\n::: pre\n\\::: not a section\n"
        );
    }

    #[test]
    fn rejects_unknown_sections_duplicates_arguments_and_bad_headers() {
        assert_eq!(
            parse("::: query\na = 1\n"),
            Err(ParseError {
                line: 1,
                kind: ParseErrorKind::UnknownSection("query".to_string()),
            })
        );
        assert_eq!(
            parse("::: vars\na = 1\n\n::: vars\nb = 2\n"),
            Err(ParseError {
                line: 4,
                kind: ParseErrorKind::DuplicatedSection("vars".to_string()),
            })
        );
        assert_eq!(
            parse("::: vars extra\na = 1\n"),
            Err(ParseError {
                line: 1,
                kind: ParseErrorKind::UnexpectedArgument("vars".to_string()),
            })
        );
        assert_eq!(
            parse("not-a-header\n"),
            Err(ParseError {
                line: 1,
                kind: ParseErrorKind::InvalidHeaderLine("not-a-header".to_string()),
            })
        );
        assert_eq!(
            parse("X-Api: 1\n\nstray line\n"),
            Err(ParseError {
                line: 3,
                kind: ParseErrorKind::ExpectedSection("stray line".to_string()),
            })
        );
    }
}
