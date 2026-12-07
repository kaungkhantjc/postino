//! Shared JSON wire types and conversions between Rust types and `prelude.js`.
//!
//! `postino_core::KeyValue`, `ConsoleLine` and `TestResult` are foreign types from this crate's
//! point of view, so they cannot derive `serde::Serialize`/`Deserialize` here (and `postino-core`
//! itself must not gain a `serde` dependency just for this). Both `QuickJsEngine` and
//! `BunScriptEngine` use these mirror types across their JS boundary.

use std::time::{Duration, UNIX_EPOCH};

use postino_core::{ConsoleLevel, ConsoleLine, KeyValue, ScriptStage, TestResult};
use serde::{Deserialize, Serialize};

use crate::types::{EnvChange, EnvScope, ScriptRequest, ScriptResponse};

/// The embedded prelude that builds `req`, `res`, `vars`, `env`, `test`, `expect` and `console`
/// on top of a plain data global (`__input`) and the `util` bindings. See `src/prelude.js`.
pub(crate) const PRELUDE_JS: &str = include_str!("prelude.js");

/// The default wall-clock time limit for a single script run, 5 seconds (see `docs/scripting.md`).
pub(crate) const TIME_LIMIT: Duration = Duration::from_secs(5);

/// A `{ key, value }` pair, the wire form of [`KeyValue`] (minus `enabled`, which scripts never
/// see: only enabled entries are passed in, per [`ScriptRequest::headers`]'s doc comment).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WireKeyValue {
    pub(crate) key: String,
    pub(crate) value: String,
}

/// The wire form of [`ScriptRequest`].
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct WireRequest {
    pub(crate) method: String,
    pub(crate) url: String,
    pub(crate) headers: Vec<WireKeyValue>,
    pub(crate) body: String,
}

impl From<&ScriptRequest> for WireRequest {
    fn from(request: &ScriptRequest) -> Self {
        WireRequest {
            method: request.method.clone(),
            url: request.url.clone(),
            headers: to_wire_kv(&request.headers),
            body: request.body.clone(),
        }
    }
}

impl From<WireRequest> for ScriptRequest {
    fn from(wire: WireRequest) -> Self {
        ScriptRequest {
            method: wire.method,
            url: wire.url,
            headers: from_wire_kv(wire.headers),
            body: wire.body,
        }
    }
}

/// The wire form of [`ScriptResponse`] sent to JavaScript. The raw body bytes are passed
/// separately so binary payloads are never lossily decoded or JSON-escaped.
#[derive(Debug, Serialize)]
pub(crate) struct WireResponse {
    pub(crate) status: u16,
    pub(crate) headers: Vec<WireKeyValue>,
    pub(crate) time_ms: f64,
    pub(crate) size: usize,
}

impl From<&ScriptResponse> for WireResponse {
    fn from(response: &ScriptResponse) -> Self {
        WireResponse {
            status: response.status,
            headers: to_wire_kv(&response.headers),
            // `time_ms` is a `u128` in the public API for headroom; every real request timing
            // fits comfortably in an `f64`, the only numeric type JavaScript has.
            time_ms: response.time_ms as f64,
            size: response.size,
        }
    }
}

/// The response metadata collected back from `prelude.js` after a post script runs. The raw body
/// is read back separately according to `body_kind` (`"none"`, `"text"`, or `"bytes"`).
#[derive(Debug, Deserialize)]
pub(crate) struct WireResponseOutput {
    pub(crate) headers: Vec<WireKeyValue>,
    pub(crate) body_kind: String,
}

/// The JSON object set as `globalThis.__input` before `prelude.js` runs.
#[derive(Debug, Serialize)]
pub(crate) struct WireInput {
    pub(crate) request: WireRequest,
    pub(crate) vars: Vec<WireKeyValue>,
    pub(crate) env: Vec<WireKeyValue>,
    pub(crate) response: Option<WireResponse>,
}

/// The wire form of an [`EnvScope`].
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WireEnvScope {
    #[default]
    Session,
    Local,
    Env,
}

impl From<WireEnvScope> for EnvScope {
    fn from(scope: WireEnvScope) -> Self {
        match scope {
            WireEnvScope::Session => EnvScope::Session,
            WireEnvScope::Local => EnvScope::Local,
            WireEnvScope::Env => EnvScope::Env,
        }
    }
}

/// The wire form of an [`EnvChange`], tagged by `type` (`"set"` or `"unset"`).
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum WireEnvChange {
    Set {
        key: String,
        value: String,
        #[serde(default)]
        scope: WireEnvScope,
    },
    Unset {
        key: String,
        #[serde(default)]
        scope: WireEnvScope,
    },
}

/// The wire form of a [`TestResult`].
#[derive(Debug, Deserialize)]
pub(crate) struct WireTestResult {
    pub(crate) name: String,
    pub(crate) passed: bool,
    pub(crate) message: Option<String>,
}

/// The wire form of a [`ConsoleLine`], `level` as the lowercase `console.*` method name.
#[derive(Debug, Deserialize)]
pub(crate) struct WireConsoleLine {
    pub(crate) level: String,
    pub(crate) text: String,
    /// `Date.now()` when it was logged, milliseconds since the Unix epoch.
    #[serde(default)]
    pub(crate) time: Option<f64>,
    /// The script line that logged it, when the stack trace had one.
    #[serde(default)]
    pub(crate) line: Option<u32>,
}

/// The JSON object `__collect()` produces after a script run.
#[derive(Debug, Deserialize)]
pub(crate) struct WireOutput {
    /// `None` after a post script (read-only `req`); `Some` after a pre script.
    pub(crate) request: Option<WireRequest>,
    /// `Some` after a post script; `None` after a pre script.
    pub(crate) response: Option<WireResponseOutput>,
    pub(crate) vars: Vec<WireKeyValue>,
    pub(crate) env_changes: Vec<WireEnvChange>,
    pub(crate) tests: Vec<WireTestResult>,
    pub(crate) console: Vec<WireConsoleLine>,
}

/// Converts enabled [`KeyValue`] entries to their wire form.
pub(crate) fn to_wire_kv(entries: &[KeyValue]) -> Vec<WireKeyValue> {
    entries
        .iter()
        .map(|entry| WireKeyValue {
            key: entry.key.clone(),
            value: entry.value.clone(),
        })
        .collect()
}

/// Converts wire entries back to enabled [`KeyValue`] entries.
pub(crate) fn from_wire_kv(entries: Vec<WireKeyValue>) -> Vec<KeyValue> {
    entries
        .into_iter()
        .map(|entry| KeyValue::new(entry.key, entry.value))
        .collect()
}

/// Converts wire environment changes back to [`EnvChange`] values.
pub(crate) fn from_wire_env_changes(changes: Vec<WireEnvChange>) -> Vec<EnvChange> {
    changes
        .into_iter()
        .map(|change| match change {
            WireEnvChange::Set { key, value, scope } => EnvChange::Set {
                key,
                value,
                scope: scope.into(),
            },
            WireEnvChange::Unset { key, scope } => EnvChange::Unset {
                key,
                scope: scope.into(),
            },
        })
        .collect()
}

/// Converts wire test results back to [`TestResult`] values.
pub(crate) fn from_wire_tests(tests: Vec<WireTestResult>) -> Vec<TestResult> {
    tests
        .into_iter()
        .map(|test| TestResult {
            name: test.name,
            passed: test.passed,
            message: test.message,
        })
        .collect()
}

/// Converts wire console lines back to [`ConsoleLine`] values. An unrecognized level (including
/// `"debug"`) maps to [`ConsoleLevel::Log`] rather than panicking.
pub(crate) fn from_wire_console(
    lines: Vec<WireConsoleLine>,
    stage: ScriptStage,
) -> Vec<ConsoleLine> {
    lines
        .into_iter()
        .map(|line| ConsoleLine {
            stage,
            time: line
                .time
                .filter(|millis| millis.is_finite() && *millis >= 0.0)
                .map(|millis| UNIX_EPOCH + Duration::from_millis(millis as u64)),
            line: line.line,
            level: match line.level.as_str() {
                "info" => ConsoleLevel::Info,
                "warn" => ConsoleLevel::Warn,
                "error" => ConsoleLevel::Error,
                _ => ConsoleLevel::Log,
            },
            text: line.text,
        })
        .collect()
}
