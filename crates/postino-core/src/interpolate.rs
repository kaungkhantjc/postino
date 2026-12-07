//! Variable interpolation of `{{ }}` markers (see `docs/format.md`).

use crate::functions::{self, Arg, FunctionError};
use crate::key_value::KeyValue;

/// The four layers of variables looked up when resolving a `{{name}}` marker, first hit wins:
///
/// 1. `request_vars`, set by the pre script for this execution only;
/// 2. `session_env`, runtime overrides set by scripts, kept for the app session;
/// 3. `collection_vars`, merged variables from enclosing `.collection.postino` files;
/// 4. `environment`, the active environment (`.local.env` merged over `.env`).
///
/// Entries with `enabled: false` are skipped, as if they were not present.
///
/// A value from `collection_vars` or `environment` may hold `{{ }}` markers of its own, such as
/// `api_url = {{base_url}}/v2` (#301): [`interpolate`] expands them, looking the names up in all
/// four layers. Values set by scripts are data and are never expanded.
#[derive(Debug, Clone, Copy, Default)]
pub struct VarScope<'a> {
    /// Variables set by the pre script (`vars.set`), highest priority.
    pub request_vars: &'a [KeyValue],
    /// Session overrides set by scripts (`env.set`), second priority.
    pub session_env: &'a [KeyValue],
    /// Variables from enclosing collection settings, third priority.
    pub collection_vars: &'a [KeyValue],
    /// The active environment, lowest priority.
    pub environment: &'a [KeyValue],
}

impl<'a> VarScope<'a> {
    /// Looks up `name` across all layers, first hit wins. Returns `None` if no enabled entry with
    /// this key exists in any layer.
    pub fn lookup(&self, name: &str) -> Option<&'a str> {
        self.lookup_layer(name).map(|(value, _)| value)
    }

    /// [`Self::lookup`], and whether the value came from a static layer (`collection_vars` or
    /// `environment`) whose own `{{ }}` markers are expanded.
    fn lookup_layer(&self, name: &str) -> Option<(&'a str, bool)> {
        Self::lookup_in(self.request_vars, name)
            .or_else(|| Self::lookup_in(self.session_env, name))
            .map(|value| (value, false))
            .or_else(|| {
                Self::lookup_in(self.collection_vars, name)
                    .or_else(|| Self::lookup_in(self.environment, name))
                    .map(|value| (value, true))
            })
    }

    /// Looks up `name` in a single layer, ignoring disabled entries.
    fn lookup_in(layer: &'a [KeyValue], name: &str) -> Option<&'a str> {
        layer
            .iter()
            .find(|entry| entry.enabled && entry.key == name)
            .map(|entry| entry.value.as_str())
    }
}

/// A problem found while interpolating a `{{ }}` marker.
///
/// None of these abort interpolation (see `docs/format.md`): the offending
/// marker is left untouched in the output and the warning is reported alongside the result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateWarning {
    /// `{{name}}` (or a bare identifier used as a function argument) did not match any variable
    /// in any layer of the [`VarScope`].
    #[error("unknown variable `{0}`")]
    UnknownVariable(String),
    /// `{{ name(args) }}` failed to evaluate: unknown function, wrong arity or a bad argument.
    #[error(transparent)]
    Function(#[from] FunctionError),
    /// An environment variable whose value refers back to itself, directly or through other
    /// variables. Holds the chain, such as `a -> b -> a`.
    #[error("circular variable reference: {0}")]
    CircularVariable(String),
}

/// The result of interpolating a piece of text: the text with every resolvable `{{ }}` marker
/// replaced, and the warnings collected along the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interpolated {
    /// The interpolated text. Markers that could not be resolved are left exactly as written.
    pub text: String,
    /// One warning per marker that could not be resolved, in the order encountered.
    pub warnings: Vec<TemplateWarning>,
}

/// Interpolates every `{{ }}` marker in `text` using `scope`.
///
/// A marker is either a variable name (`{{name}}`, whitespace inside the braces is allowed) or
/// a function call (`{{ name(arg, ...) }}`, see [`crate::functions`]). The value of an
/// environment variable is interpolated in turn, so `api_url = {{base_url}}/v2` gives the URL
/// with `base_url` replaced (#301); a value that leads back to its own variable stops with a
/// [`TemplateWarning::CircularVariable`]. Any other replacement text is copied as is and never
/// rescanned: a value set by a script, a function result. A marker that cannot be
/// resolved (unknown variable, unknown function, wrong arity, bad argument) is left untouched in
/// the output and reported as a warning. An unmatched `{{` with no following `}}` is also left
/// untouched, with no warning: it is not a marker.
pub fn interpolate(text: &str, scope: &VarScope) -> Interpolated {
    let mut expanding = Vec::new();
    let mut warnings = Vec::new();
    let text = interpolate_in(text, scope, &mut expanding, &mut warnings);
    Interpolated { text, warnings }
}

/// [`interpolate`], with the environment variables being expanded (to catch a cycle) and the
/// warnings found so far, nested ones included.
fn interpolate_in(
    text: &str,
    scope: &VarScope,
    expanding: &mut Vec<String>,
    warnings: &mut Vec<TemplateWarning>,
) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;

    loop {
        let Some(start) = rest.find("{{") else {
            output.push_str(rest);
            break;
        };
        output.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            // No closing marker anywhere in the remaining text: not a marker, keep it as is.
            output.push_str(&rest[start..]);
            break;
        };
        let raw = &after_open[..end];
        let full_marker = &rest[start..start + 2 + end + 2];
        match resolve_marker(raw, scope, expanding, warnings) {
            Ok(value) => output.push_str(&value),
            Err(warning) => {
                output.push_str(full_marker);
                warnings.push(warning);
            }
        }
        rest = &after_open[end + 2..];
    }
    output
}

/// The value of the variable `name`, an environment one with its own markers expanded (#301).
/// Warnings from inside the value go to `warnings`; the error is about `name` itself.
fn variable_value(
    name: &str,
    scope: &VarScope,
    expanding: &mut Vec<String>,
    warnings: &mut Vec<TemplateWarning>,
) -> Result<String, TemplateWarning> {
    let (value, from_environment) = scope
        .lookup_layer(name)
        .ok_or_else(|| TemplateWarning::UnknownVariable(name.to_string()))?;
    if !from_environment || !value.contains("{{") {
        return Ok(value.to_string());
    }
    if let Some(start) = expanding.iter().position(|open| open == name) {
        let mut chain = expanding[start..].to_vec();
        chain.push(name.to_string());
        return Err(TemplateWarning::CircularVariable(chain.join(" -> ")));
    }
    expanding.push(name.to_string());
    let text = interpolate_in(value, scope, expanding, warnings);
    expanding.pop();
    Ok(text)
}

/// Whether a [`VariableSpan`] is a plain variable reference or a template function call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableKind {
    /// `{{name}}`, a reference to a variable.
    Variable,
    /// `{{ name(args) }}`, a call to a built-in template function.
    FunctionCall,
}

/// A `{{ }}` marker found in a piece of text, without resolving it.
///
/// Used by the UI to style variable chips: an unstyled range of `text` around each marker,
/// underlined when the name is not a known variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableSpan {
    /// The byte range of the whole marker, including the `{{` and `}}` delimiters.
    pub range: std::ops::Range<usize>,
    /// The variable or function name, trimmed of surrounding whitespace.
    pub name: String,
    /// Whether `name` is a variable or a function call.
    pub kind: VariableKind,
}

/// Finds every `{{ }}` marker in `text`, without resolving it.
///
/// Reuses the same marker scan as [`interpolate`]: a marker is `{{` followed, later in the text,
/// by `}}`; an unmatched `{{` with no closing `}}` is not a marker and is not reported. A marker
/// is a [`VariableKind::FunctionCall`] when its content parses as `name(args)`
/// ([`parse_call`]), a [`VariableKind::Variable`] otherwise, whatever its content: this mirrors
/// [`resolve_marker`], which resolves a non-call marker as a variable name unconditionally.
#[must_use]
pub fn variable_spans(text: &str) -> Vec<VariableSpan> {
    let mut spans = Vec::new();
    let mut rest = text;
    let mut offset = 0;

    while let Some(start) = rest.find("{{") {
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            break;
        };
        let raw = &after_open[..end];
        let marker_start = offset + start;
        let marker_end = marker_start + 2 + end + 2;
        let trimmed = raw.trim();
        let (name, kind) = match parse_call(trimmed) {
            Some((name, _args)) => (name.to_string(), VariableKind::FunctionCall),
            None => (trimmed.to_string(), VariableKind::Variable),
        };
        spans.push(VariableSpan {
            range: marker_start..marker_end,
            name,
            kind,
        });
        offset = marker_end;
        rest = &after_open[end + 2..];
    }

    spans
}

/// The template function that inserts an OAuth 2.0 token: `{{ oauthToken("acme-sso") }}`, or
/// `{{ oauthToken("acme-sso", "id_token") }}`. The runner obtains the token before the request is
/// resolved and hands it in as the variable [`oauth_token_variable`] names.
pub const OAUTH_TOKEN_FUNCTION: &str = "oauthToken";

/// The token kinds [`OAUTH_TOKEN_FUNCTION`] accepts as its second argument.
pub const OAUTH_TOKEN_KINDS: [&str; 2] = ["access_token", "id_token"];

/// The name of the variable that carries the `kind` token of `profile` for
/// [`OAUTH_TOKEN_FUNCTION`]. It starts with a control character, so no environment, session or
/// script variable can collide with it.
pub fn oauth_token_variable(profile: &str, kind: &str) -> String {
    format!("\u{1}oauthToken\u{1}{profile}\u{1}{kind}")
}

/// The `(profile, kind)` of every [`OAUTH_TOKEN_FUNCTION`] call in `text`, in order, with their
/// arguments resolved in `scope`. Calls that are not valid are left out: interpolating them
/// reports why.
pub fn oauth_token_calls(text: &str, scope: &VarScope) -> Vec<(String, String)> {
    variable_spans(text)
        .into_iter()
        .filter(|span| span.kind == VariableKind::FunctionCall && span.name == OAUTH_TOKEN_FUNCTION)
        .filter_map(|span| {
            let raw = &text[span.range.start + 2..span.range.end - 2];
            let (_, args) = parse_call(raw.trim())?;
            oauth_token_args(&resolve_args(args, scope).ok()?).ok()
        })
        .collect()
}

/// Reads the arguments of an [`OAUTH_TOKEN_FUNCTION`] call: a profile name, and optionally a
/// token kind, `access_token` by default.
fn oauth_token_args(args: &[Arg]) -> Result<(String, String), FunctionError> {
    let text = |index: usize| match args.get(index) {
        Some(Arg::Str(value)) => Ok(value.clone()),
        Some(Arg::Int(value)) => Err(FunctionError::InvalidArgument {
            function: OAUTH_TOKEN_FUNCTION.to_string(),
            message: format!("expected a string, got the integer {value}"),
        }),
        None => Ok(String::new()),
    };
    if args.is_empty() || args.len() > 2 {
        return Err(FunctionError::Arity {
            function: OAUTH_TOKEN_FUNCTION.to_string(),
            expected: 1,
            got: args.len(),
        });
    }
    let profile = text(0)?;
    let kind = match text(1)? {
        kind if kind.is_empty() => OAUTH_TOKEN_KINDS[0].to_string(),
        kind if OAUTH_TOKEN_KINDS.contains(&kind.as_str()) => kind,
        other => {
            return Err(FunctionError::InvalidArgument {
                function: OAUTH_TOKEN_FUNCTION.to_string(),
                message: format!(
                    "the token kind must be access_token or id_token, got \"{other}\""
                ),
            });
        }
    };
    Ok((profile, kind))
}

/// Resolves the content of a single `{{ ... }}` marker (without the braces) to its replacement
/// text, or the warning explaining why it could not be resolved.
fn resolve_marker(
    raw: &str,
    scope: &VarScope,
    expanding: &mut Vec<String>,
    warnings: &mut Vec<TemplateWarning>,
) -> Result<String, TemplateWarning> {
    let trimmed = raw.trim();
    match parse_call(trimmed) {
        Some((OAUTH_TOKEN_FUNCTION, args)) => {
            let args = resolve_args_in(args, scope, expanding, warnings)?;
            let (profile, kind) = oauth_token_args(&args)?;
            scope
                .lookup(&oauth_token_variable(&profile, &kind))
                .map(str::to_string)
                .ok_or_else(|| {
                    TemplateWarning::Function(FunctionError::InvalidArgument {
                        function: OAUTH_TOKEN_FUNCTION.to_string(),
                        message: format!(
                            "no {kind} for the OAuth profile \"{profile}\": it is obtained when the request is sent"
                        ),
                    })
                })
        }
        Some((name, args)) => {
            let args = resolve_args_in(args, scope, expanding, warnings)?;
            functions::call(name, &args).map_err(TemplateWarning::from)
        }
        None => variable_value(trimmed, scope, expanding, warnings),
    }
}

/// If `trimmed` has the shape `name(args)`, splits it into the function name and the raw,
/// unparsed argument list. Returns `None` for a plain variable name.
fn parse_call(trimmed: &str) -> Option<(&str, &str)> {
    let open = trimmed.find('(')?;
    if !trimmed.ends_with(')') {
        return None;
    }
    let name = trimmed[..open].trim();
    if name.is_empty() || !is_identifier(name) {
        return None;
    }
    let args = &trimmed[open + 1..trimmed.len() - 1];
    Some((name, args))
}

/// Whether `s` looks like a function or variable identifier: starts with a letter or
/// underscore, followed by letters, digits or underscores.
fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// Parses and resolves a raw, comma-separated argument list into [`Arg`] values, resolving bare
/// identifiers as variables through `scope`.
fn resolve_args(raw: &str, scope: &VarScope) -> Result<Vec<Arg>, TemplateWarning> {
    resolve_args_in(raw, scope, &mut Vec::new(), &mut Vec::new())
}

/// [`resolve_args`] inside an interpolation: an environment variable passed as an argument is
/// expanded like a `{{name}}` marker.
fn resolve_args_in(
    raw: &str,
    scope: &VarScope,
    expanding: &mut Vec<String>,
    warnings: &mut Vec<TemplateWarning>,
) -> Result<Vec<Arg>, TemplateWarning> {
    split_args(raw)
        .into_iter()
        .map(|token| resolve_arg(token.trim(), scope, expanding, warnings))
        .collect()
}

/// Splits a raw argument list on top-level commas, respecting double-quoted string literals so
/// a comma inside a string does not split it. Returns an empty list for an empty (or
/// whitespace-only) input.
fn split_args(raw: &str) -> Vec<&str> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0;
    for (index, ch) in raw.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            ',' => {
                result.push(&raw[start..index]);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    result.push(&raw[start..]);
    result
}

/// Resolves a single trimmed argument token to an [`Arg`]: a double-quoted string literal, an
/// integer literal, or a bare identifier looked up as a variable.
fn resolve_arg(
    token: &str,
    scope: &VarScope,
    expanding: &mut Vec<String>,
    warnings: &mut Vec<TemplateWarning>,
) -> Result<Arg, TemplateWarning> {
    if let Some(literal) = parse_string_literal(token) {
        return Ok(Arg::Str(literal));
    }
    if let Ok(value) = token.parse::<i64>() {
        return Ok(Arg::Int(value));
    }
    variable_value(token, scope, expanding, warnings).map(Arg::Str)
}

/// Parses a double-quoted string literal with `\"` and `\\` escapes. Returns `None` if `token`
/// is not a well formed literal (missing quotes, or an escape other than `\"`/`\\`).
fn parse_string_literal(token: &str) -> Option<String> {
    let inner = token.strip_prefix('"')?.strip_suffix('"')?;
    let mut result = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                '"' => result.push('"'),
                '\\' => result.push('\\'),
                _ => return None,
            }
        } else {
            result.push(c);
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn scope<'a>(vars: &'a [KeyValue]) -> VarScope<'a> {
        VarScope {
            environment: vars,
            ..VarScope::default()
        }
    }

    #[test]
    fn an_environment_value_expands_its_own_variables() {
        let vars = [
            KeyValue::new("api_url", "{{base_url}}/api/{{ version }}"),
            KeyValue::new("base_url", "https://{{host}}"),
            KeyValue::new("host", "example.com"),
            KeyValue::new("version", "v2"),
        ];
        let result = interpolate("GET {{api_url}}/users", &scope(&vars));
        assert_eq!(result.text, "GET https://example.com/api/v2/users");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn a_session_override_reaches_inside_an_environment_value() {
        let environment = [
            KeyValue::new("api_url", "{{base_url}}/api"),
            KeyValue::new("base_url", "https://prod.example.com"),
        ];
        let session_env = [KeyValue::new("base_url", "http://localhost:8080")];
        let scope = VarScope {
            session_env: &session_env,
            environment: &environment,
            ..VarScope::default()
        };
        assert_eq!(
            interpolate("{{api_url}}", &scope).text,
            "http://localhost:8080/api"
        );
    }

    #[test]
    fn values_set_by_scripts_are_not_expanded() {
        let environment = [KeyValue::new("x", "expanded")];
        let request_vars = [KeyValue::new("template", "Hi {{x}}")];
        let scope = VarScope {
            request_vars: &request_vars,
            environment: &environment,
            ..VarScope::default()
        };
        let result = interpolate("{{template}}", &scope);
        assert_eq!(result.text, "Hi {{x}}");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn an_unknown_name_inside_a_value_is_reported_and_kept() {
        let vars = [KeyValue::new("url", "{{scheme}}://example.com")];
        let result = interpolate("{{url}}", &scope(&vars));
        assert_eq!(result.text, "{{scheme}}://example.com");
        assert_eq!(
            result.warnings,
            vec![TemplateWarning::UnknownVariable("scheme".to_string())]
        );
    }

    #[test]
    fn a_cycle_is_reported_and_its_marker_kept() {
        let vars = [
            KeyValue::new("a", "<{{b}}>"),
            KeyValue::new("b", "[{{a}}]"),
            KeyValue::new("self", "{{self}}!"),
        ];
        let result = interpolate("{{a}} {{self}}", &scope(&vars));
        assert_eq!(result.text, "<[{{a}}]> {{self}}!");
        assert_eq!(
            result.warnings,
            vec![
                TemplateWarning::CircularVariable("a -> b -> a".to_string()),
                TemplateWarning::CircularVariable("self -> self".to_string()),
            ]
        );
    }

    #[test]
    fn a_composed_variable_works_as_a_function_argument() {
        let vars = [
            KeyValue::new("credentials", "{{user}}:{{password}}"),
            KeyValue::new("user", "ada"),
            KeyValue::new("password", "secret"),
        ];
        let result = interpolate("{{ base64Encode(credentials) }}", &scope(&vars));
        assert_eq!(result.text, "YWRhOnNlY3JldA==");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn replaces_a_simple_variable() {
        let vars = [KeyValue::new("name", "world")];
        let result = interpolate("hello {{name}}", &scope(&vars));
        assert_eq!(result.text, "hello world");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn allows_whitespace_inside_braces() {
        let vars = [KeyValue::new("name", "world")];
        let result = interpolate("hello {{ name }}", &scope(&vars));
        assert_eq!(result.text, "hello world");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn missing_variable_is_left_untouched_with_a_warning() {
        let result = interpolate("hello {{missing}}", &scope(&[]));
        assert_eq!(result.text, "hello {{missing}}");
        assert_eq!(
            result.warnings,
            vec![TemplateWarning::UnknownVariable("missing".to_string())]
        );
    }

    #[test]
    fn request_vars_take_priority_over_session_env_and_environment() {
        let request_vars = [KeyValue::new("id", "from-request")];
        let session_env = [KeyValue::new("id", "from-session")];
        let environment = [KeyValue::new("id", "from-environment")];
        let scope = VarScope {
            request_vars: &request_vars,
            session_env: &session_env,
            environment: &environment,
            ..VarScope::default()
        };
        assert_eq!(interpolate("{{id}}", &scope).text, "from-request");
    }

    #[test]
    fn session_env_takes_priority_over_environment() {
        let session_env = [KeyValue::new("id", "from-session")];
        let environment = [KeyValue::new("id", "from-environment")];
        let scope = VarScope {
            session_env: &session_env,
            environment: &environment,
            ..VarScope::default()
        };
        assert_eq!(interpolate("{{id}}", &scope).text, "from-session");
    }

    #[test]
    fn falls_through_to_the_next_layer_when_disabled() {
        let mut request_vars = [KeyValue::new("id", "from-request")];
        request_vars[0].enabled = false;
        let environment = [KeyValue::new("id", "from-environment")];
        let scope = VarScope {
            request_vars: &request_vars,
            environment: &environment,
            ..VarScope::default()
        };
        assert_eq!(interpolate("{{id}}", &scope).text, "from-environment");
    }

    #[test]
    fn does_not_expand_a_script_value_twice() {
        // A value set by a script contains a marker, which must not be expanded further.
        let session_env = [KeyValue::new("outer", "{{inner}}")];
        let environment = [KeyValue::new("inner", "leaked")];
        let scope = VarScope {
            session_env: &session_env,
            environment: &environment,
            ..VarScope::default()
        };
        let result = interpolate("{{outer}}", &scope);
        assert_eq!(result.text, "{{inner}}");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn handles_unicode_variable_values() {
        let vars = [KeyValue::new("greeting", "héllo wörld 世界")];
        let result = interpolate("say: {{greeting}}!", &scope(&vars));
        assert_eq!(result.text, "say: héllo wörld 世界!");
    }

    #[test]
    fn handles_adjacent_markers() {
        let vars = [KeyValue::new("a", "1"), KeyValue::new("b", "2")];
        let result = interpolate("{{a}}{{b}}", &scope(&vars));
        assert_eq!(result.text, "12");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn unmatched_opening_braces_are_left_untouched() {
        let result = interpolate("hello {{name", &scope(&[]));
        assert_eq!(result.text, "hello {{name");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn unmatched_closing_braces_are_left_untouched() {
        let result = interpolate("hello name}}", &scope(&[]));
        assert_eq!(result.text, "hello name}}");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn lone_brace_is_left_untouched() {
        let result = interpolate("cost: {5}", &scope(&[]));
        assert_eq!(result.text, "cost: {5}");
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn calls_a_function_with_no_arguments() {
        let result = interpolate("{{ uuid() }}", &scope(&[]));
        assert!(result.warnings.is_empty());
        assert!(result.text.parse::<uuid::Uuid>().is_ok());
    }

    #[test]
    fn calls_a_function_with_string_and_int_literal_arguments() {
        let result = interpolate(r#"{{ base64Encode("user:pass") }}"#, &scope(&[]));
        assert_eq!(result.text, functions::base64_encode("user:pass"));
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn calls_a_function_with_a_variable_argument() {
        let vars = [KeyValue::new("username", "tanis")];
        let result = interpolate("{{ base64Encode(username) }}", &scope(&vars));
        assert_eq!(result.text, functions::base64_encode("tanis"));
        assert!(result.warnings.is_empty());
    }

    #[test]
    fn each_call_occurrence_is_evaluated_independently() {
        // "|" (not "-") separates the two calls: a UUID itself contains dashes.
        let result = interpolate("{{ uuid() }}|{{ uuid() }}", &scope(&[]));
        let parts: Vec<&str> = result.text.split('|').collect();
        assert_eq!(parts.len(), 2);
        assert_ne!(parts[0], parts[1]);
    }

    #[test]
    fn unknown_function_is_left_untouched_with_a_warning() {
        let result = interpolate("{{ notAFunction() }}", &scope(&[]));
        assert_eq!(result.text, "{{ notAFunction() }}");
        assert_eq!(result.warnings.len(), 1);
    }

    #[test]
    fn wrong_arity_is_left_untouched_with_a_warning() {
        let result = interpolate("{{ uuid(1) }}", &scope(&[]));
        assert_eq!(result.text, "{{ uuid(1) }}");
        assert_eq!(result.warnings.len(), 1);
    }

    #[test]
    fn bad_argument_type_is_left_untouched_with_a_warning() {
        let result = interpolate(r#"{{ randomInt("a", 1) }}"#, &scope(&[]));
        assert_eq!(result.text, r#"{{ randomInt("a", 1) }}"#);
        assert_eq!(result.warnings.len(), 1);
    }

    #[test]
    fn unknown_variable_argument_is_left_untouched_with_a_warning() {
        let result = interpolate("{{ base64Encode(missing) }}", &scope(&[]));
        assert_eq!(result.text, "{{ base64Encode(missing) }}");
        assert_eq!(
            result.warnings,
            vec![TemplateWarning::UnknownVariable("missing".to_string())]
        );
    }

    #[test]
    fn variable_spans_finds_a_plain_variable() {
        let spans = variable_spans("hello {{name}}");
        assert_eq!(
            spans,
            vec![VariableSpan {
                range: 6..14,
                name: "name".to_string(),
                kind: VariableKind::Variable,
            }]
        );
        assert_eq!(&"hello {{name}}"[6..14], "{{name}}");
    }

    #[test]
    fn variable_spans_trims_whitespace_inside_braces() {
        let spans = variable_spans("{{ name }}");
        assert_eq!(spans[0].name, "name");
        assert_eq!(spans[0].kind, VariableKind::Variable);
    }

    #[test]
    fn variable_spans_classifies_a_function_call() {
        let spans = variable_spans(r#"{{ base64Encode("a") }}"#);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "base64Encode");
        assert_eq!(spans[0].kind, VariableKind::FunctionCall);
    }

    #[test]
    fn variable_spans_finds_several_markers_in_order() {
        let spans = variable_spans("{{a}} and {{b}}");
        let names: Vec<&str> = spans.iter().map(|span| span.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn variable_spans_ignores_an_unmatched_opening_marker() {
        let spans = variable_spans("hello {{name");
        assert!(spans.is_empty());
    }

    #[test]
    fn variable_spans_has_correct_byte_ranges_around_multi_byte_utf8_text() {
        let text = "héllo wörld {{name}} 世界";
        let spans = variable_spans(text);
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(&text[span.range.clone()], "{{name}}");
        assert_eq!(span.name, "name");
    }

    #[test]
    fn oauth_token_reads_the_token_the_runner_handed_in() {
        let request_vars = vec![
            KeyValue::new(oauth_token_variable("acme-sso", "access_token"), "tok"),
            KeyValue::new(oauth_token_variable("acme-sso", "id_token"), "idt"),
            KeyValue::new("which", "acme-sso"),
        ];
        let scope = VarScope {
            request_vars: &request_vars,
            ..VarScope::default()
        };
        assert_eq!(
            interpolate("X {{ oauthToken(\"acme-sso\") }}", &scope).text,
            "X tok"
        );
        assert_eq!(
            interpolate("{{oauthToken(which, \"id_token\")}}", &scope).text,
            "idt"
        );
        let missing = interpolate("{{ oauthToken(\"other\") }}", &scope);
        assert_eq!(missing.text, "{{ oauthToken(\"other\") }}");
        assert_eq!(missing.warnings.len(), 1);
        assert_eq!(interpolate("{{ oauthToken() }}", &scope).warnings.len(), 1);
        assert_eq!(
            interpolate("{{ oauthToken(\"a\", \"refresh_token\") }}", &scope)
                .warnings
                .len(),
            1
        );
        assert_eq!(
            oauth_token_calls(
                "{{ oauthToken(\"a\") }} {{ uuid() }} {{oauthToken(which, \"id_token\")}}",
                &scope
            ),
            vec![
                ("a".to_string(), "access_token".to_string()),
                ("acme-sso".to_string(), "id_token".to_string())
            ]
        );
        // An environment variable can never be mistaken for a token.
        assert!(oauth_token_variable("a", "access_token").starts_with('\u{1}'));
    }

    #[test]
    fn collection_vars_sit_between_session_env_and_environment() {
        let request_vars = [KeyValue::new("a", "from-request")];
        let session_env = [
            KeyValue::new("a", "from-session"),
            KeyValue::new("b", "from-session"),
        ];
        let mut disabled_col = KeyValue::new("d", "disabled-collection");
        disabled_col.enabled = false;
        let collection_vars = [
            KeyValue::new("a", "from-collection"),
            KeyValue::new("b", "from-collection"),
            KeyValue::new("c", "from-collection"),
            disabled_col,
        ];
        let environment = [
            KeyValue::new("a", "from-env"),
            KeyValue::new("b", "from-env"),
            KeyValue::new("c", "from-env"),
            KeyValue::new("d", "from-env"),
        ];
        let scope = VarScope {
            request_vars: &request_vars,
            session_env: &session_env,
            collection_vars: &collection_vars,
            environment: &environment,
        };
        assert_eq!(
            interpolate("{{a}}|{{b}}|{{c}}|{{d}}", &scope).text,
            "from-request|from-session|from-collection|from-env"
        );
    }

    #[test]
    fn a_collection_var_expands_markers_from_other_layers() {
        let collection_vars = [KeyValue::new("usersUrl", "{{baseUrl}}/users")];
        let environment = [KeyValue::new("baseUrl", "https://api.example.com")];
        let scope = VarScope {
            collection_vars: &collection_vars,
            environment: &environment,
            ..VarScope::default()
        };
        let result = interpolate("{{usersUrl}}", &scope);
        assert_eq!(result.text, "https://api.example.com/users");
        assert!(result.warnings.is_empty());
    }
}
