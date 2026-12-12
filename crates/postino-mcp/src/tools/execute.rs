//! Request execution tool (`execute_request`) reusing `postino-runner`, `postino-script`,
//! `postino-http`, and `postino-oauth`.
//!
//! Script execution defaults to Postino's GUI-configured `script_runtime` and
//! `script_timeout_secs` from `settings.toml`, with an optional per-call `runtime` override
//! (`quickjs` or `bun`). `QuickJs` runs in an isolated 32 MiB sandbox with no host access; `Bun`
//! runs in a persistent local `bun` subprocess in the workspace root with **unsandboxed** local
//! filesystem, network, and `node_modules` access.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use postino_core::{ConsoleLevel, Environment, KeyValue, Response, ScriptStage, log_safe};
use postino_http::{InvalidCertificates, SendOptions};
use postino_oauth::{MemoryStore, NoSignIn, OAuthNote, OAuthRun, OAuthStep};
use postino_runner::{FailedStage, OAuthConfig, RunResult, Runner, ScriptEngine, SessionEnv};
use postino_script::{EnvChange as ScriptEnvChange, EnvScope, ScriptRuntime};
use postino_workspace::{
    EnvChange as WorkspaceEnvChange, EnvLayer, Workspace, validate_environment_name,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::McpServerError;
use crate::settings::{UserSettings, load_user_settings};
use crate::tools::open_workspace;
use crate::tools::requests::{resolve_existing_request_file, validate_request_id};

/// Maximum number of cached [`ScriptEngine`] instances kept across calls (LRU eviction).
pub const MAX_CACHED_ENGINES: usize = 4;

/// Maximum response body bytes returned by MCP in `preview` mode (256 KiB).
pub const PREVIEW_BODY_MAX_BYTES: usize = 256 * 1024;

/// Cache key for a warm [`ScriptEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EngineCacheKey {
    workspace_root: PathBuf,
    runtime: ScriptRuntime,
    timeout_secs: u64,
}

/// Shared, thread-safe execution state held by the MCP server across `execute_request` calls:
/// bounded script engine cache, per-workspace/environment [`SessionEnv`], and in-memory OAuth
/// token store.
#[derive(Clone, Default)]
pub struct ExecutionState {
    engines: Arc<Mutex<VecDeque<(EngineCacheKey, Arc<dyn ScriptEngine>)>>>,
    sessions: Arc<Mutex<HashMap<(PathBuf, Option<String>), SessionEnv>>>,
    oauth_store: Arc<MemoryStore>,
}

impl ExecutionState {
    /// Creates a fresh [`ExecutionState`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a cached [`ScriptEngine`] for `(workspace_root, runtime, timeout_secs)`, creating
    /// one on miss and evicting the least-recently-used entry when over [`MAX_CACHED_ENGINES`].
    pub(crate) fn script_engine(
        &self,
        workspace_root: &Path,
        runtime: ScriptRuntime,
        timeout_secs: u64,
    ) -> Arc<dyn ScriptEngine> {
        let key = EngineCacheKey {
            workspace_root: workspace_root.to_path_buf(),
            runtime,
            timeout_secs,
        };
        let mut cache = self.engines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(cached_key, _)| *cached_key == key)
            && let Some(entry) = cache.remove(pos)
        {
            let engine = Arc::clone(&entry.1);
            cache.push_back(entry);
            return engine;
        }
        if cache.len() >= MAX_CACHED_ENGINES {
            let _ = cache.pop_front();
        }
        let engine = postino_script::build_engine(
            runtime,
            Some(workspace_root),
            Duration::from_secs(timeout_secs),
        );
        cache.push_back((key, Arc::clone(&engine)));
        engine
    }

    #[cfg(test)]
    fn cached_engine_count(&self) -> usize {
        self.engines.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn take_or_reset_session(
        &self,
        workspace_root: &Path,
        env_name: Option<&str>,
        reset: bool,
    ) -> SessionEnv {
        let key = (workspace_root.to_path_buf(), env_name.map(str::to_string));
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if reset {
            sessions.remove(&key);
            SessionEnv::new()
        } else {
            sessions.get(&key).cloned().unwrap_or_default()
        }
    }

    fn save_session(&self, workspace_root: &Path, env_name: Option<&str>, session: SessionEnv) {
        let key = (workspace_root.to_path_buf(), env_name.map(str::to_string));
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.insert(key, session);
    }
}

/// Optional per-call JavaScript runtime override.
///
/// - `quickjs`: Embedded QuickJS sandbox (32 MiB limit, no filesystem, no network, no `require`).
/// - `bun`: Local warm Bun subprocess in the workspace root (**unsandboxed**: full local
///   filesystem, network, and workspace `node_modules` access).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScriptRuntimeOverride {
    /// Embedded sandboxed QuickJS engine.
    Quickjs,
    /// Unsandboxed local Bun worker with workspace `node_modules` and host access.
    Bun,
}

impl From<ScriptRuntimeOverride> for ScriptRuntime {
    fn from(value: ScriptRuntimeOverride) -> Self {
        match value {
            ScriptRuntimeOverride::Quickjs => ScriptRuntime::QuickJs,
            ScriptRuntimeOverride::Bun => ScriptRuntime::Bun,
        }
    }
}

/// Controls how the response body is returned in MCP output (applied AFTER `Runner` completes,
/// so post-scripts and tests always see the full HTTP response).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BodyMode {
    /// Returns up to 256 KiB (UTF-8 boundary safe for text, raw-byte slice for base64 binary).
    #[default]
    Preview,
    /// Returns the entire response body available from Postino's HTTP runner.
    Full,
}

/// Input for `execute_request`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecuteRequestInput {
    /// Absolute path to the Postino workspace root directory.
    pub workspace_root: String,
    /// Workspace-relative request id (e.g. `"auth/login.postino"`).
    pub request_id: String,
    /// Optional environment name (under `environments/`, merging `.local.env` over `.env`).
    #[serde(default)]
    pub env: Option<String>,
    /// Optional in-memory variable overrides for this execution only (never persisted to disk).
    #[serde(default)]
    pub vars: Option<BTreeMap<String, String>>,
    /// Optional per-call script runtime override (`quickjs` sandboxed or `bun` unsandboxed).
    /// When omitted, uses Postino's saved GUI `script_runtime` setting (falling back to QuickJS).
    /// Applies to this execution only; never modifies global settings.
    #[serde(default)]
    pub runtime: Option<ScriptRuntimeOverride>,
    /// Response body output mode: `preview` (default, up to 256 KiB) or `full`.
    #[serde(default)]
    pub body_mode: BodyMode,
    /// Optional HTTP request timeout override in seconds (does not change script timeout).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// When `true`, accepts invalid TLS certificates without failing or warning for this call.
    #[serde(default)]
    pub insecure: Option<bool>,
    /// When `true`, clears cached `SessionEnv` variables for this workspace/environment first.
    #[serde(default)]
    pub reset_session: bool,
}

/// A single HTTP header entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HeaderEntry {
    /// Header name.
    pub name: String,
    /// Header value.
    pub value: String,
}

/// Safe summary of the resolved request sent over the wire (query strings and sensitive header
/// values redacted via `postino_core::log_safe`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedRequestSummary {
    /// HTTP method.
    pub method: String,
    /// Request URL with query string, fragment, and credentials redacted.
    pub url: String,
    /// Headers sent, with sensitive values redacted.
    pub headers: Vec<HeaderEntry>,
}

/// Response body encoding in MCP output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BodyEncoding {
    /// Valid UTF-8 text.
    Utf8,
    /// Base64-encoded binary bytes.
    Base64,
}

/// HTTP response payload returned by `execute_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResponseOutput {
    /// HTTP status code.
    pub status: u16,
    /// Total request duration in milliseconds.
    pub time_ms: u64,
    /// Response headers in wire order.
    pub headers: Vec<HeaderEntry>,
    /// Response body (UTF-8 text or base64 depending on `body_encoding`).
    pub body: String,
    /// Whether `body` is `utf8` text or `base64` binary.
    pub body_encoding: BodyEncoding,
    /// Active MCP body mode (`preview` or `full`).
    pub body_mode: BodyMode,
    /// Whether MCP output truncated `body` relative to `total_bytes`.
    pub body_truncated: bool,
    /// Total body length in bytes after post-scripts completed.
    pub total_bytes: usize,
    /// Raw payload bytes represented in `body` (before base64 encoding for binary payloads).
    pub returned_bytes: usize,
    /// TLS certificate warning when `invalid_certificates` was `SendWithWarning`.
    pub tls_warning: Option<String>,
    /// Whether the request fell back to legacy TLS (`native-tls`).
    pub legacy_tls: bool,
}

/// Result of a single `test(name, fn)` call in pre/post scripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TestOutput {
    /// Test name.
    pub name: String,
    /// Whether the test passed.
    pub passed: bool,
    /// Failure message if failed.
    pub message: Option<String>,
}

/// A single `console.*` line captured from pre/post scripts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConsoleOutput {
    /// Severity (`log`, `info`, `warn`, `error`).
    pub level: String,
    /// Script stage (`pre` or `post`).
    pub stage: String,
    /// 1-based line number in the script when available.
    pub line: Option<u32>,
    /// Logged message text.
    pub text: String,
}

/// Summary of an OAuth 2.0 step recorded during token acquisition (all secrets already masked by
/// `postino-oauth`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OAuthStepOutput {
    /// OAuth profile name.
    pub profile: String,
    /// Step kind (`note` or `exchange`).
    pub kind: String,
    /// Human-readable description (secrets masked).
    pub detail: String,
}

/// Summary of a persisted environment change (`env` or `local` scope) applied to disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PersistedEnvChangeOutput {
    /// Target file layer (`base` or `local`).
    pub layer: String,
    /// Variable key name (value is intentionally omitted).
    pub key: String,
    /// Operation (`set` or `unset`).
    pub op: String,
}

/// Complete output of `execute_request`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExecuteRequestOutput {
    /// Executed workspace-relative request id.
    pub request_id: String,
    /// Effective JavaScript runtime used (`quickjs` or `bun`).
    pub script_runtime: String,
    /// Pipeline stage that failed (`auth`, `pre`, `send`, `post`), or `None` on success.
    pub failed_stage: Option<String>,
    /// Failure message if `failed_stage` is `Some`.
    pub error: Option<String>,
    /// Redacted summary of the request sent over the wire.
    pub resolved_request: Option<ResolvedRequestSummary>,
    /// Response payload (body, headers, timing) when received.
    pub response: Option<ResponseOutput>,
    /// Script `test()` results in execution order.
    pub tests: Vec<TestOutput>,
    /// Script `console.*` lines in execution order.
    pub console: Vec<ConsoleOutput>,
    /// Masked OAuth 2.0 steps recorded before sending.
    pub oauth_steps: Vec<OAuthStepOutput>,
    /// Template interpolation, TLS, or env-persistence warnings.
    pub warnings: Vec<String>,
    /// Persisted `.env` / `.local.env` changes written to disk by scripts.
    pub persisted_env_changes: Vec<PersistedEnvChangeOutput>,
}

/// Executes a single `.postino` request asynchronously on Tokio's blocking pool so the async MCP
/// runtime is never blocked by synchronous HTTP or script execution.
pub async fn execute_request_async(
    state: ExecutionState,
    input: ExecuteRequestInput,
) -> Result<ExecuteRequestOutput, McpServerError> {
    tokio::task::spawn_blocking(move || execute_request(&state, input))
        .await
        .map_err(|error| McpServerError::Server(format!("execution task failed: {error}")))?
}

/// Executes a single `.postino` request synchronously, loading Postino's saved user settings.
pub fn execute_request(
    state: &ExecutionState,
    input: ExecuteRequestInput,
) -> Result<ExecuteRequestOutput, McpServerError> {
    let settings = load_user_settings();
    execute_request_with_settings(state, input, &settings)
}

/// Executes a single `.postino` request with explicit [`UserSettings`] (used by tests to avoid
/// depending on the host user's `settings.toml`).
pub fn execute_request_with_settings(
    state: &ExecutionState,
    input: ExecuteRequestInput,
    settings: &UserSettings,
) -> Result<ExecuteRequestOutput, McpServerError> {
    validate_request_id(&input.request_id)?;
    if let Some(env_name) = input.env.as_deref() {
        validate_environment_name(env_name)?;
    }

    let (canonical_root, workspace) = open_workspace(&input.workspace_root)?;
    let _ = resolve_existing_request_file(&canonical_root, &input.request_id)?;

    let request = workspace.load_request(&input.request_id)?;
    let collections: Vec<postino_core::CollectionSettings> = workspace
        .collection_chain(&input.request_id)?
        .into_iter()
        .map(|(_, settings)| settings)
        .collect();

    let mut environment = match input.env.as_deref() {
        Some(name) => workspace.load_environment(name)?,
        None => Environment::default(),
    };
    if let Some(vars) = &input.vars {
        overlay_vars(&mut environment.variables, vars);
    }

    // Precedence: per-call override -> saved GUI setting -> QuickJS default.
    let effective_runtime = input
        .runtime
        .map(ScriptRuntime::from)
        .unwrap_or(settings.script_runtime);
    let engine = state.script_engine(
        &canonical_root,
        effective_runtime,
        settings.script_timeout_secs,
    );

    let mut options: SendOptions = settings.send_options();
    if let Some(timeout_secs) = input.timeout_secs {
        options.timeout = Duration::from_secs(timeout_secs.max(1));
    }
    if input.insecure == Some(true) {
        options.invalid_certificates = InvalidCertificates::Accept;
    }

    let profiles = workspace.load_project()?.oauth_profiles();
    let oauth = OAuthConfig {
        workspace: postino_oauth::workspace_id(&canonical_root),
        profiles: Arc::new(profiles),
        store: Arc::clone(&state.oauth_store) as Arc<dyn postino_oauth::TokenStore>,
        sign_in: Arc::new(NoSignIn),
    };

    let runner = Runner::new(engine, options)
        .with_base_dir(Some(canonical_root.clone()))
        .with_oauth(oauth);

    let mut session =
        state.take_or_reset_session(&canonical_root, input.env.as_deref(), input.reset_session);

    let result = runner.run_with_collections(&request, &collections, &environment, &mut session);

    log_execution_summary(&input.request_id, &result);

    let mut extra_warnings = Vec::new();
    let persisted_env_changes = apply_persisted_env_changes(
        &workspace,
        &environment.name,
        &mut session,
        &result.persisted_env_changes,
        &mut extra_warnings,
    );
    state.save_session(&canonical_root, input.env.as_deref(), session);

    Ok(format_run_result(
        input.request_id,
        effective_runtime,
        input.body_mode,
        result,
        extra_warnings,
        persisted_env_changes,
    ))
}

fn overlay_vars(base: &mut Vec<KeyValue>, over: &BTreeMap<String, String>) {
    for (key, value) in over {
        match base.iter_mut().find(|entry| entry.key == *key) {
            Some(entry) => {
                entry.value.clone_from(value);
                entry.enabled = true;
            }
            None => base.push(KeyValue::new(key.clone(), value.clone())),
        }
    }
}

/// Applies `env`/`local` scoped script changes to disk and unsets persisted keys from `session`
/// (matching `postino-cli/src/run.rs:apply_persisted_env_changes`).
fn apply_persisted_env_changes(
    workspace: &Workspace,
    env_name: &str,
    session: &mut SessionEnv,
    changes: &[ScriptEnvChange],
    warnings: &mut Vec<String>,
) -> Vec<PersistedEnvChangeOutput> {
    if changes.is_empty() {
        return Vec::new();
    }
    if env_name.is_empty() {
        warnings.push(
            "ignoring persisted env scope without an active environment; kept in session"
                .to_string(),
        );
        return Vec::new();
    }
    let mut ws_changes = Vec::new();
    let mut summary = Vec::new();
    for change in changes {
        let (layer, layer_name) = match change.scope() {
            EnvScope::Local => (EnvLayer::Local, "local"),
            EnvScope::Env => (EnvLayer::Base, "base"),
            EnvScope::Session => continue,
        };
        match change {
            ScriptEnvChange::Set { key, value, .. } => {
                ws_changes.push(WorkspaceEnvChange::Set {
                    layer,
                    key: key.clone(),
                    value: value.clone(),
                });
                summary.push(PersistedEnvChangeOutput {
                    layer: layer_name.to_string(),
                    key: key.clone(),
                    op: "set".to_string(),
                });
            }
            ScriptEnvChange::Unset { key, .. } => {
                ws_changes.push(WorkspaceEnvChange::Remove {
                    layer,
                    key: key.clone(),
                });
                summary.push(PersistedEnvChangeOutput {
                    layer: layer_name.to_string(),
                    key: key.clone(),
                    op: "unset".to_string(),
                });
            }
        }
    }
    if ws_changes.is_empty() {
        return Vec::new();
    }
    match workspace.apply_env_updates(env_name, &ws_changes) {
        Ok(()) => {
            for change in changes {
                session.unset(change.key());
            }
            summary
        }
        Err(error) => {
            warnings.push(format!(
                "cannot persist environment changes for {env_name:?}: {error}; kept in session"
            ));
            Vec::new()
        }
    }
}

fn log_execution_summary(request_id: &str, result: &RunResult) {
    let url = result
        .resolved_request
        .as_ref()
        .map(|req| log_safe::url_for_log(&req.url).into_owned())
        .unwrap_or_default();
    let status = result
        .response
        .as_ref()
        .map(|res| res.status.to_string())
        .unwrap_or_else(|| "none".to_string());
    log::info!("mcp execute_request {request_id} url={url} status={status}");
}

fn format_run_result(
    request_id: String,
    runtime: ScriptRuntime,
    body_mode: BodyMode,
    result: RunResult,
    mut extra_warnings: Vec<String>,
    persisted_env_changes: Vec<PersistedEnvChangeOutput>,
) -> ExecuteRequestOutput {
    let (failed_stage, error) = match &result.failed_stage {
        None => (None, None),
        Some(FailedStage::Auth) => (
            Some("auth".to_string()),
            Some(
                result
                    .oauth_error()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "getting the OAuth token failed".to_string()),
            ),
        ),
        Some(FailedStage::Pre(err)) => (Some("pre".to_string()), Some(err.to_string())),
        Some(FailedStage::Send(err)) => (Some("send".to_string()), Some(err.to_string())),
        Some(FailedStage::Post(err)) => (Some("post".to_string()), Some(err.to_string())),
    };

    let resolved_request = result
        .resolved_request
        .as_ref()
        .map(|req| ResolvedRequestSummary {
            method: req.method.to_string(),
            url: log_safe::url_for_log(&req.url).into_owned(),
            headers: req
                .headers
                .iter()
                .map(|h| HeaderEntry {
                    name: h.name.clone(),
                    value: log_safe::header_value_for_log(&h.name, &h.value).to_string(),
                })
                .collect(),
        });

    let response = result
        .response
        .as_ref()
        .map(|res| format_response(res, body_mode));

    let tests = result
        .tests
        .into_iter()
        .map(|t| TestOutput {
            name: t.name,
            passed: t.passed,
            message: t.message,
        })
        .collect();

    let console = result
        .console
        .into_iter()
        .map(|line| ConsoleOutput {
            level: match line.level {
                ConsoleLevel::Log => "log",
                ConsoleLevel::Info => "info",
                ConsoleLevel::Warn => "warn",
                ConsoleLevel::Error => "error",
            }
            .to_string(),
            stage: match line.stage {
                ScriptStage::Pre => "pre",
                ScriptStage::Post => "post",
            }
            .to_string(),
            line: line.line,
            text: line.text,
        })
        .collect();

    let mut oauth_steps = Vec::new();
    for run in result.oauth.iter().chain(result.oauth_more.iter()) {
        collect_oauth_steps(run, &mut oauth_steps);
    }

    let mut warnings: Vec<String> = result.warnings.iter().map(ToString::to_string).collect();
    warnings.append(&mut extra_warnings);

    ExecuteRequestOutput {
        request_id,
        script_runtime: match runtime {
            ScriptRuntime::QuickJs => "quickjs",
            ScriptRuntime::Bun => "bun",
        }
        .to_string(),
        failed_stage,
        error,
        resolved_request,
        response,
        tests,
        console,
        oauth_steps,
        warnings,
        persisted_env_changes,
    }
}

/// Formats a [`Response`] into [`ResponseOutput`], applying MCP `body_mode` truncation ONLY after
/// `Runner` has completed all post-scripts and tests.
pub(crate) fn format_response(response: &Response, body_mode: BodyMode) -> ResponseOutput {
    let total_bytes = response.body.len();
    let max_bytes = match body_mode {
        BodyMode::Preview => PREVIEW_BODY_MAX_BYTES,
        BodyMode::Full => usize::MAX,
    };

    let (body, body_encoding, returned_bytes) = match std::str::from_utf8(&response.body) {
        Ok(text) => {
            if total_bytes <= max_bytes {
                (text.to_string(), BodyEncoding::Utf8, total_bytes)
            } else {
                let cut = text.floor_char_boundary(max_bytes);
                (text[..cut].to_string(), BodyEncoding::Utf8, cut)
            }
        }
        Err(_) => {
            let cut = total_bytes.min(max_bytes);
            let encoded = base64::engine::general_purpose::STANDARD.encode(&response.body[..cut]);
            (encoded, BodyEncoding::Base64, cut)
        }
    };

    ResponseOutput {
        status: response.status,
        time_ms: u64::try_from(response.time.as_millis()).unwrap_or(u64::MAX),
        headers: response
            .headers
            .iter()
            .map(|h| HeaderEntry {
                name: h.name.clone(),
                value: h.value.clone(),
            })
            .collect(),
        body,
        body_encoding,
        body_mode,
        body_truncated: returned_bytes < total_bytes,
        total_bytes,
        returned_bytes,
        tls_warning: response.tls_warning.clone(),
        legacy_tls: response.legacy_tls,
    }
}

fn collect_oauth_steps(run: &OAuthRun, out: &mut Vec<OAuthStepOutput>) {
    for step in &run.steps {
        match step {
            OAuthStep::Note { note, .. } => {
                let detail = match note {
                    OAuthNote::Expired { has_refresh, .. } => {
                        if *has_refresh {
                            "token expired; refreshing".to_string()
                        } else {
                            "token expired; requesting new token".to_string()
                        }
                    }
                    OAuthNote::NoToken => "no stored token; running grant".to_string(),
                    OAuthNote::RefreshRejected => {
                        "refresh token rejected; falling back to grant".to_string()
                    }
                    OAuthNote::SigningIn => "browser sign-in requested".to_string(),
                    OAuthNote::NewToken { .. } => "stored new token".to_string(),
                    OAuthNote::Failed { message } => format!("failed: {message}"),
                };
                out.push(OAuthStepOutput {
                    profile: run.profile.clone(),
                    kind: "note".to_string(),
                    detail,
                });
            }
            OAuthStep::Exchange(exchange) => {
                let status = exchange
                    .response
                    .as_ref()
                    .map(|r| r.status.to_string())
                    .unwrap_or_else(|| "error".to_string());
                out.push(OAuthStepOutput {
                    profile: run.profile.clone(),
                    kind: "exchange".to_string(),
                    detail: format!(
                        "{} {} -> {}",
                        exchange.request.method,
                        log_safe::url_for_log(&exchange.request.url),
                        status
                    ),
                });
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::fs;

    use postino_http::test_support::{StubResponse, TestServer};
    use pretty_assertions::assert_eq;

    use super::*;

    fn temp_workspace_with_env(base_url: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::create_dir_all(dir.path().join("environments")).unwrap();
        fs::write(
            dir.path().join("environments/dev.env"),
            format!("base={base_url}\n"),
        )
        .unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        (dir, root)
    }

    #[test]
    fn execute_request_runs_pipeline_session_persisted_env_and_collections() {
        let server = TestServer::start();
        let handle = server.serve(|captured| match captured.url.as_str() {
            "/login" => StubResponse::new(200)
                .with_header("Content-Type", "application/json")
                .with_body(r#"{"token":"sess-tok","refresh":"ref-42"}"#),
            "/me" => {
                let has_auth = captured.headers.iter().any(|(k, v)| {
                    k.eq_ignore_ascii_case("authorization") && v == "Bearer sess-tok"
                });
                let has_col = captured
                    .headers
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case("x-col") && v == "inherited");
                if has_auth && has_col {
                    StubResponse::new(200).with_body(r#"{"ok":true}"#)
                } else {
                    StubResponse::new(401).with_body(r#"{"ok":false}"#)
                }
            }
            _ => StubResponse::new(404),
        });

        let (dir, root) = temp_workspace_with_env(&server.url());
        fs::create_dir_all(dir.path().join("api")).unwrap();
        fs::write(
            dir.path().join("api/.collection.postino"),
            "X-Col: inherited\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("api/login.postino"),
            "POST {{base}}/login\n\n::: post\n\
             const data = res.json();\n\
             env.set(\"token\", data.token);\n\
             env.set(\"refreshToken\", data.refresh, \"local\");\n\
             console.log(\"logged in\");\n\
             test(\"status 200\", () => expect(res.status).toBe(200));\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("api/me.postino"),
            "GET {{base}}/me\nAuthorization: Bearer {{token}}\n\n::: post\n\
             test(\"authorized\", () => expect(res.status).toBe(200));\n",
        )
        .unwrap();

        let state = ExecutionState::new();
        let settings = UserSettings::default();

        // 1. Login sets session var `token` and persists `refreshToken` to `.local.env`.
        let login = execute_request_with_settings(
            &state,
            ExecuteRequestInput {
                workspace_root: root.clone(),
                request_id: "api/login.postino".to_string(),
                env: Some("dev".to_string()),
                vars: None,
                runtime: None,
                body_mode: BodyMode::Preview,
                timeout_secs: None,
                insecure: None,
                reset_session: false,
            },
            &settings,
        )
        .unwrap();
        assert_eq!(login.failed_stage, None);
        assert_eq!(login.script_runtime, "quickjs");
        assert_eq!(login.response.as_ref().unwrap().status, 200);
        assert_eq!(login.tests.len(), 1);
        assert!(login.tests[0].passed);
        assert_eq!(login.console.len(), 1);
        assert_eq!(login.console[0].text, "logged in");
        assert_eq!(
            login.persisted_env_changes,
            vec![PersistedEnvChangeOutput {
                layer: "local".to_string(),
                key: "refreshToken".to_string(),
                op: "set".to_string(),
            }]
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("environments/dev.local.env")).unwrap(),
            "refreshToken=ref-42\n"
        );

        // 2. Second call reuses `SessionEnv` (`{{token}}`) and collection header (`X-Col`).
        let me = execute_request_with_settings(
            &state,
            ExecuteRequestInput {
                workspace_root: root.clone(),
                request_id: "api/me.postino".to_string(),
                env: Some("dev".to_string()),
                vars: None,
                runtime: None,
                body_mode: BodyMode::Preview,
                timeout_secs: None,
                insecure: None,
                reset_session: false,
            },
            &settings,
        )
        .unwrap();
        assert_eq!(me.response.as_ref().unwrap().status, 200);
        assert!(me.tests[0].passed);
        // Sensitive Authorization header is redacted in resolved_request summary.
        let auth_header = me
            .resolved_request
            .as_ref()
            .unwrap()
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("authorization"))
            .unwrap();
        assert_eq!(auth_header.value, log_safe::REDACTED);

        // 3. `reset_session: true` clears `{{token}}` so `/me` gets 401.
        let me_reset = execute_request_with_settings(
            &state,
            ExecuteRequestInput {
                workspace_root: root,
                request_id: "api/me.postino".to_string(),
                env: Some("dev".to_string()),
                vars: None,
                runtime: None,
                body_mode: BodyMode::Preview,
                timeout_secs: None,
                insecure: None,
                reset_session: true,
            },
            &settings,
        )
        .unwrap();
        assert_eq!(me_reset.response.as_ref().unwrap().status, 401);

        drop(server);
        handle.join().unwrap();
    }

    #[test]
    fn body_preview_truncates_after_post_scripts_and_full_returns_all() {
        // Multi-byte UTF-8 body > 256 KiB ("é" is 2 bytes).
        let large_text = "é".repeat(150_000); // 300,000 bytes
        let expected_len = large_text.len();

        let server = TestServer::start();
        let body_clone = large_text.clone();
        let handle = server.serve(move |_| StubResponse::new(200).with_body(body_clone.clone()));

        let (dir, root) = temp_workspace_with_env(&server.url());
        fs::write(
            dir.path().join("big.postino"),
            format!(
                "GET {{{{base}}}}/big\n\n::: post\n\
                 test(\"sees full body\", () => expect(res.size).toBe({expected_len}));\n"
            ),
        )
        .unwrap();

        let state = ExecutionState::new();
        let settings = UserSettings::default();

        // Preview mode truncates MCP output after post-script sees full 300,000 bytes.
        let preview = execute_request_with_settings(
            &state,
            ExecuteRequestInput {
                workspace_root: root.clone(),
                request_id: "big.postino".to_string(),
                env: Some("dev".to_string()),
                vars: None,
                runtime: None,
                body_mode: BodyMode::Preview,
                timeout_secs: None,
                insecure: None,
                reset_session: false,
            },
            &settings,
        )
        .unwrap();
        assert!(preview.tests[0].passed);
        let res = preview.response.unwrap();
        assert_eq!(res.body_encoding, BodyEncoding::Utf8);
        assert_eq!(res.body_mode, BodyMode::Preview);
        assert!(res.body_truncated);
        assert_eq!(res.total_bytes, expected_len);
        assert!(res.returned_bytes <= PREVIEW_BODY_MAX_BYTES);
        assert_eq!(res.body.len(), res.returned_bytes);

        // Full mode returns all 300,000 bytes.
        let full = execute_request_with_settings(
            &state,
            ExecuteRequestInput {
                workspace_root: root,
                request_id: "big.postino".to_string(),
                env: Some("dev".to_string()),
                vars: None,
                runtime: None,
                body_mode: BodyMode::Full,
                timeout_secs: None,
                insecure: None,
                reset_session: false,
            },
            &settings,
        )
        .unwrap();
        let res = full.response.unwrap();
        assert!(!res.body_truncated);
        assert_eq!(res.total_bytes, expected_len);
        assert_eq!(res.returned_bytes, expected_len);
        assert_eq!(res.body, large_text);

        drop(server);
        handle.join().unwrap();
    }

    #[test]
    fn binary_response_encodes_as_base64_in_preview_and_full() {
        let mut raw = vec![0xFFu8, 0x00, 0xFE, 0x01];
        raw.extend(std::iter::repeat_n(0xABu8, PREVIEW_BODY_MAX_BYTES + 10));
        let response = Response {
            status: 200,
            headers: vec![],
            size: raw.len(),
            body: raw.clone(),
            time: Duration::from_millis(5),
            tls_warning: None,
            legacy_tls: false,
        };

        let preview = format_response(&response, BodyMode::Preview);
        assert_eq!(preview.body_encoding, BodyEncoding::Base64);
        assert!(preview.body_truncated);
        assert_eq!(preview.total_bytes, raw.len());
        assert_eq!(preview.returned_bytes, PREVIEW_BODY_MAX_BYTES);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&preview.body)
                .unwrap(),
            raw[..PREVIEW_BODY_MAX_BYTES]
        );

        let full = format_response(&response, BodyMode::Full);
        assert_eq!(full.body_encoding, BodyEncoding::Base64);
        assert!(!full.body_truncated);
        assert_eq!(full.returned_bytes, raw.len());
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&full.body)
                .unwrap(),
            raw
        );
    }

    #[test]
    fn runtime_precedence_and_bounded_engine_cache() {
        let server = TestServer::start();
        let handle = server.serve(|_| StubResponse::new(200).with_body("ok"));
        let (dir, root) = temp_workspace_with_env(&server.url());
        fs::write(dir.path().join("ping.postino"), "GET {{base}}/ping\n").unwrap();

        let state = ExecutionState::new();
        // Saved GUI setting is Bun, but per-call override selects QuickJS.
        let bun_settings = UserSettings {
            script_runtime: ScriptRuntime::Bun,
            ..UserSettings::default()
        };
        let out = execute_request_with_settings(
            &state,
            ExecuteRequestInput {
                workspace_root: root,
                request_id: "ping.postino".to_string(),
                env: Some("dev".to_string()),
                vars: None,
                runtime: Some(ScriptRuntimeOverride::Quickjs),
                body_mode: BodyMode::Preview,
                timeout_secs: None,
                insecure: None,
                reset_session: false,
            },
            &bun_settings,
        )
        .unwrap();
        assert_eq!(out.script_runtime, "quickjs");
        assert_eq!(out.response.unwrap().status, 200);

        // Engine cache never exceeds MAX_CACHED_ENGINES (4).
        for timeout in 1..=6 {
            let _ = state.script_engine(dir.path(), ScriptRuntime::QuickJs, timeout);
        }
        assert_eq!(state.cached_engine_count(), MAX_CACHED_ENGINES);

        drop(server);
        handle.join().unwrap();
    }
}
