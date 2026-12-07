//! [`BunScriptEngine`], a warm persistent Bun-backed [`crate::ScriptEngine`] implementation.
//!
//! Spawns one `bun` subprocess per workspace root with `current_dir` set to that workspace so
//! scripts can resolve local `package.json` and `node_modules`. IPC runs over a loopback TCP
//! socket (`127.0.0.1:0`) authenticated with a per-session random token, using length-prefixed
//! binary frames so `console.*` or raw stdout writes never corrupt framing and binary response
//! bodies are transferred byte-for-byte without base64 or UTF-8 decoding.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use postino_core::ScriptStage;
use serde::{Deserialize, Serialize};

use crate::engine::ScriptEngine;
use crate::error::ScriptError;
use crate::types::{
    PostContext, PostOutcome, PreContext, PreOutcome, ScriptRequest, ScriptResponse,
};
use crate::wire::{
    PRELUDE_JS, TIME_LIMIT, WireInput, WireOutput, WireRequest, WireResponse, from_wire_console,
    from_wire_env_changes, from_wire_kv, from_wire_tests, to_wire_kv,
};

/// Embedded Bun worker loop, sent to the worker over the authenticated IPC channel at startup.
const BUN_WORKER_JS: &str = include_str!("bun_worker.js");

/// Tiny bootstrap passed to `bun -e`: monitors `stdin` for EOF (parent liveness), connects to
/// the loopback TCP listener, authenticates with the session token, receives `BUN_WORKER_JS`
/// and `PRELUDE_JS`, and starts the worker loop.
const BOOTSTRAP_JS: &str = r#"
process.stdin.on("end", () => process.exit(0));
process.stdin.on("close", () => process.exit(0));
process.stdin.on("error", () => process.exit(0));
process.stdin.resume();
const net = require("node:net");
const port = Number(process.env.POSTINO_IPC_PORT);
const token = Buffer.from(process.env.POSTINO_IPC_TOKEN || "", "utf8");
const socket = net.createConnection({ host: "127.0.0.1", port }, () => {
    socket.setNoDelay(true);
    const hdr = Buffer.allocUnsafe(4);
    hdr.writeUInt32BE(token.length, 0);
    socket.write(hdr);
    socket.write(token);
});
socket.on("error", () => process.exit(1));
let buf = Buffer.alloc(0);
const frames = [];
function onData(chunk) {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 4) {
        const len = buf.readUInt32BE(0);
        if (buf.length < 4 + len) break;
        frames.push(buf.subarray(4, 4 + len).toString("utf8"));
        buf = buf.subarray(4 + len);
        if (frames.length === 2) {
            socket.off("data", onData);
            const [workerSrc, preludeSrc] = frames;
            new Function("socket", "preludeSource", "nodeRequire", workerSrc)(socket, preludeSrc, require);
            return;
        }
    }
}
socket.on("data", onData);
"#;

/// Maximum time to wait for a newly spawned Bun worker to connect and finish its handshake.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Sanity limit for an incoming JSON metadata frame (64 MiB).
const MAX_META_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Sanity limit for an incoming raw binary body frame (256 MiB).
const MAX_BODY_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// A [`ScriptEngine`] backed by a persistent warm Bun subprocess.
///
/// The worker is spawned lazily on the first non-empty script run with its working directory set
/// to `workspace_root`, and kept alive across runs for low latency. If a script exceeds the
/// configured timeout or the worker crashes, the subprocess is killed, reaped, and respawned on
/// the next run. Dropping the engine kills and reaps the worker.
#[derive(Debug)]
pub struct BunScriptEngine {
    workspace_root: PathBuf,
    bun_path: PathBuf,
    timeout: Duration,
    worker: Mutex<Option<BunWorker>>,
}

impl BunScriptEngine {
    /// Creates a new `BunScriptEngine` whose worker runs with `current_dir` set to
    /// `workspace_root`, using `bun` from `PATH` and the default 5 second per-script timeout.
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            bun_path: PathBuf::from("bun"),
            timeout: TIME_LIMIT,
            worker: Mutex::new(None),
        }
    }

    /// Overrides the per-script execution timeout (defaults to 5 seconds).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the `bun` executable path (defaults to `"bun"`, resolved via `PATH`).
    #[must_use]
    pub fn with_bun_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.bun_path = path.into();
        self
    }

    /// Executes a single script on the warm worker, respawning once if an idle worker died
    /// before receiving the request.
    fn run_script(
        &self,
        filename: &str,
        script: &str,
        input: &WireInput,
        response_bytes: &[u8],
    ) -> Result<BunRun, ScriptError> {
        let meta = BunRequestMeta {
            filename,
            script,
            input,
        };
        let meta_json = serde_json::to_vec(&meta).map_err(|error| {
            ScriptError::Engine(format!("could not encode script input: {error}"))
        })?;

        let mut guard = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let had_existing = guard.is_some();
        if guard.is_none() {
            *guard = Some(BunWorker::spawn(&self.bun_path, &self.workspace_root)?);
        }

        let deadline = Instant::now() + self.timeout;
        let send_result = match guard.as_mut() {
            Some(worker) => worker.send_request(&meta_json, response_bytes, deadline),
            None => {
                return Err(ScriptError::Engine(
                    "Bun worker not initialized".to_string(),
                ));
            }
        };

        if let Err(err) = send_result {
            // Drop and reap the broken worker. If it was an existing warm worker that exited
            // while idle, respawn once and retry the request.
            *guard = None;
            if is_timeout(&err) {
                return Err(ScriptError::Timeout);
            }
            if !had_existing {
                return Err(ScriptError::Engine(format!(
                    "failed to send script to Bun worker: {err}"
                )));
            }
            let mut fresh = BunWorker::spawn(&self.bun_path, &self.workspace_root)?;
            let retry_deadline = Instant::now() + self.timeout;
            fresh
                .send_request(&meta_json, response_bytes, retry_deadline)
                .map_err(|retry_err| {
                    if is_timeout(&retry_err) {
                        ScriptError::Timeout
                    } else {
                        ScriptError::Engine(format!(
                            "failed to send script to Bun worker after respawn: {retry_err}"
                        ))
                    }
                })?;
            *guard = Some(fresh);
        }

        let reply_result = match guard.as_mut() {
            Some(worker) => worker.read_reply(deadline),
            None => {
                return Err(ScriptError::Engine(
                    "Bun worker not initialized".to_string(),
                ));
            }
        };

        match reply_result {
            Ok((reply_meta_bytes, reply_body_bytes)) => {
                let reply: BunReplyMeta =
                    serde_json::from_slice(&reply_meta_bytes).map_err(|error| {
                        *guard = None;
                        ScriptError::Engine(format!("could not decode Bun worker output: {error}"))
                    })?;
                let response_body =
                    reply
                        .output
                        .response
                        .as_ref()
                        .and_then(|res| match res.body_kind.as_str() {
                            "text" | "bytes" => Some(reply_body_bytes),
                            _ => None,
                        });
                Ok(BunRun {
                    output: reply.output,
                    response_body,
                    script_error: reply.script_error.map(ScriptError::from),
                })
            }
            Err(err) => {
                // Kill and reap the worker on timeout or crash so the next run spawns cleanly.
                *guard = None;
                if is_timeout(&err) {
                    Err(ScriptError::Timeout)
                } else {
                    Err(ScriptError::Engine(format!(
                        "Bun worker terminated unexpectedly: {err}"
                    )))
                }
            }
        }
    }
}

impl ScriptEngine for BunScriptEngine {
    fn run_pre(&self, script: &str, ctx: PreContext) -> Result<PreOutcome, ScriptError> {
        if script.trim().is_empty() {
            return Ok(PreOutcome {
                request: ctx.request,
                vars: ctx.vars,
                env_changes: Vec::new(),
                console: Vec::new(),
                tests: Vec::new(),
            });
        }

        let input = WireInput {
            request: WireRequest::from(&ctx.request),
            vars: to_wire_kv(&ctx.vars),
            env: to_wire_kv(&ctx.env),
            response: None,
        };
        let run = self.run_script("pre-script", script, &input, &[])?;
        if let Some(error) = run.script_error {
            return Err(error);
        }
        let output = run.output;
        let request = output
            .request
            .map(ScriptRequest::from)
            .unwrap_or(ctx.request);
        Ok(PreOutcome {
            request,
            vars: from_wire_kv(output.vars),
            env_changes: from_wire_env_changes(output.env_changes),
            console: from_wire_console(output.console, ScriptStage::Pre),
            tests: from_wire_tests(output.tests),
        })
    }

    fn run_post(&self, script: &str, ctx: PostContext) -> Result<PostOutcome, ScriptError> {
        if script.trim().is_empty() {
            return Ok(PostOutcome {
                response: ctx.response,
                vars: ctx.vars,
                env_changes: Vec::new(),
                console: Vec::new(),
                tests: Vec::new(),
                script_error: None,
            });
        }

        let input = WireInput {
            request: WireRequest::from(&ctx.request),
            vars: to_wire_kv(&ctx.vars),
            env: to_wire_kv(&ctx.env),
            response: Some(WireResponse::from(&ctx.response)),
        };
        let run = self.run_script("post-script", script, &input, &ctx.response.body)?;
        let output = run.output;
        let (headers, body, size) = match output.response {
            Some(wire) => {
                let (body, size) = match run.response_body {
                    Some(mutated) => {
                        let len = mutated.len();
                        (mutated, len)
                    }
                    None => (ctx.response.body, ctx.response.size),
                };
                (from_wire_kv(wire.headers), body, size)
            }
            None => (ctx.response.headers, ctx.response.body, ctx.response.size),
        };
        let response = ScriptResponse {
            status: ctx.response.status,
            headers,
            body,
            time_ms: ctx.response.time_ms,
            size,
        };
        Ok(PostOutcome {
            response,
            vars: from_wire_kv(output.vars),
            env_changes: from_wire_env_changes(output.env_changes),
            console: from_wire_console(output.console, ScriptStage::Post),
            tests: from_wire_tests(output.tests),
            script_error: run.script_error,
        })
    }
}

/// A live Bun worker subprocess and its authenticated loopback TCP channel.
#[derive(Debug)]
struct BunWorker {
    /// Held open solely so the OS closes the pipe on parent exit, signaling the worker to exit.
    stdin: Option<ChildStdin>,
    stream: Option<TcpStream>,
    child: Child,
}

impl BunWorker {
    fn spawn(bun_path: &PathBuf, workspace_root: &PathBuf) -> Result<Self, ScriptError> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| {
            ScriptError::Engine(format!("could not bind Bun IPC listener: {error}"))
        })?;
        let port = listener
            .local_addr()
            .map_err(|error| {
                ScriptError::Engine(format!("could not read Bun IPC listener port: {error}"))
            })?
            .port();
        listener.set_nonblocking(true).map_err(|error| {
            ScriptError::Engine(format!(
                "could not configure Bun IPC listener non-blocking: {error}"
            ))
        })?;

        let token = generate_session_token()?;

        let mut command = Command::new(bun_path);
        command
            .current_dir(workspace_root)
            // Disable Bun's auto-install so missing packages fail immediately instead of
            // downloading from npm or hanging in workspaces without node_modules.
            .arg("--no-install")
            .arg("-e")
            .arg(BOOTSTRAP_JS)
            .env("POSTINO_IPC_PORT", port.to_string())
            .env("POSTINO_IPC_TOKEN", &token)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                ScriptError::Engine(format!(
                    "Bun executable `{}` was not found in PATH: {error}",
                    bun_path.display()
                ))
            } else {
                ScriptError::Engine(format!(
                    "failed to start Bun worker `{}`: {error}",
                    bun_path.display()
                ))
            }
        })?;

        let stdin = child.stdin.take();
        let mut worker = BunWorker {
            stdin,
            stream: None,
            child,
        };

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut stream = accept_authenticated(&listener, &token, &mut worker.child, deadline)?;
        drop(listener);

        let _ = stream.set_nodelay(true);
        write_frame(&mut stream, BUN_WORKER_JS.as_bytes(), deadline).map_err(|error| {
            ScriptError::Engine(format!("failed to send Bun worker source: {error}"))
        })?;
        write_frame(&mut stream, PRELUDE_JS.as_bytes(), deadline).map_err(|error| {
            ScriptError::Engine(format!("failed to send prelude to Bun worker: {error}"))
        })?;
        // Wait for the 0-byte ready frame so the worker loop is active before any request.
        let ready = read_frame(&mut stream, 16, deadline).map_err(|error| {
            ScriptError::Engine(format!("Bun worker failed during initialization: {error}"))
        })?;
        if !ready.is_empty() {
            return Err(ScriptError::Engine(
                "unexpected handshake payload from Bun worker".to_string(),
            ));
        }

        worker.stream = Some(stream);
        Ok(worker)
    }

    fn send_request(
        &mut self,
        meta_json: &[u8],
        body_bytes: &[u8],
        deadline: Instant,
    ) -> io::Result<()> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| io::Error::new(ErrorKind::NotConnected, "worker stream closed"))?;
        write_frame(stream, meta_json, deadline)?;
        write_frame(stream, body_bytes, deadline)?;
        Ok(())
    }

    fn read_reply(&mut self, deadline: Instant) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| io::Error::new(ErrorKind::NotConnected, "worker stream closed"))?;
        let meta = read_frame(stream, MAX_META_FRAME_BYTES, deadline)?;
        let body = read_frame(stream, MAX_BODY_FRAME_BYTES, deadline)?;
        Ok((meta, body))
    }
}

impl Drop for BunWorker {
    fn drop(&mut self) {
        drop(self.stdin.take());
        drop(self.stream.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Accepts connections on `listener` until one presents `expected_token`, the child exits, or
/// `deadline` expires. Rejects unauthenticated local connections and keeps waiting.
fn accept_authenticated(
    listener: &TcpListener,
    expected_token: &str,
    child: &mut Child,
    deadline: Instant,
) -> Result<TcpStream, ScriptError> {
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    continue;
                }
                if let Ok(token_bytes) = read_frame(&mut stream, 256, deadline)
                    && token_bytes == expected_token.as_bytes()
                {
                    return Ok(stream);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(ScriptError::Engine(format!(
                        "Bun worker exited during startup with status {status}"
                    )));
                }
                if Instant::now() >= deadline {
                    return Err(ScriptError::Engine(
                        "timed out waiting for Bun worker to connect".to_string(),
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                return Err(ScriptError::Engine(format!(
                    "failed to accept Bun worker connection: {err}"
                )));
            }
        }
    }
}

/// Generates a 32-byte random hex token for authenticating the loopback IPC socket.
fn generate_session_token() -> Result<String, ScriptError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| {
        ScriptError::Engine(format!("could not generate IPC auth token: {error}"))
    })?;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn remaining_time(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(ErrorKind::TimedOut, "script timed out"))
}

fn write_frame(stream: &mut TcpStream, payload: &[u8], deadline: Instant) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "IPC frame exceeds 4 GiB"))?;
    let timeout = remaining_time(deadline)?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(&len.to_be_bytes())?;
    if !payload.is_empty() {
        let timeout = remaining_time(deadline)?;
        stream.set_write_timeout(Some(timeout))?;
        stream.write_all(payload)?;
    }
    Ok(())
}

fn read_frame(stream: &mut TcpStream, max_bytes: usize, deadline: Instant) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    read_exact_deadline(stream, &mut header, deadline)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > max_bytes {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("IPC frame size {len} exceeds limit {max_bytes}"),
        ));
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        read_exact_deadline(stream, &mut buf, deadline)?;
    }
    Ok(buf)
}

fn read_exact_deadline(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        let timeout = remaining_time(deadline)?;
        stream.set_read_timeout(Some(timeout))?;
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "IPC stream closed",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn is_timeout(err: &io::Error) -> bool {
    matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

/// Decoded outcome of one worker round-trip.
struct BunRun {
    output: WireOutput,
    response_body: Option<Vec<u8>>,
    script_error: Option<ScriptError>,
}

/// Request metadata JSON sent in frame 1 to `bun_worker.js`.
#[derive(Serialize)]
struct BunRequestMeta<'a> {
    filename: &'a str,
    script: &'a str,
    input: &'a WireInput,
}

/// Reply metadata JSON received in frame 1 from `bun_worker.js`.
#[derive(Deserialize)]
struct BunReplyMeta {
    output: WireOutput,
    script_error: Option<BunWireError>,
}

/// Wire form of a caught JavaScript error from `bun_worker.js`.
#[derive(Deserialize)]
struct BunWireError {
    kind: String,
    message: String,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    stack: Option<String>,
}

impl From<BunWireError> for ScriptError {
    fn from(wire: BunWireError) -> Self {
        if wire.kind == "syntax" {
            ScriptError::Syntax {
                message: wire.message,
                line: wire.line,
            }
        } else {
            ScriptError::Runtime {
                message: wire.message,
                stack: wire.stack,
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::types::{EnvChange, EnvScope};
    use postino_core::{ConsoleLevel, KeyValue};
    use pretty_assertions::assert_eq;
    use std::fs;

    fn bun_available() -> bool {
        Command::new("bun")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn base_request() -> ScriptRequest {
        ScriptRequest {
            method: "GET".to_string(),
            url: "https://example.com".to_string(),
            headers: vec![KeyValue::new("Accept", "application/json")],
            body: String::new(),
        }
    }

    fn pre_ctx() -> PreContext {
        PreContext {
            request: base_request(),
            vars: Vec::new(),
            env: Vec::new(),
        }
    }

    fn post_ctx(body: Vec<u8>) -> PostContext {
        let size = body.len();
        PostContext {
            request: base_request(),
            response: ScriptResponse {
                status: 200,
                headers: vec![KeyValue::new("Content-Type", "application/octet-stream")],
                body,
                time_ms: 42,
                size,
            },
            vars: Vec::new(),
            env: Vec::new(),
        }
    }

    #[test]
    fn missing_bun_executable_returns_descriptive_error() {
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path())
            .with_bun_path("postino-definitely-nonexistent-bun-binary-12345");
        let err = engine
            .run_pre("vars.set('a', '1');", pre_ctx())
            .unwrap_err();
        match err {
            ScriptError::Engine(msg) => {
                assert!(msg.contains("not found in PATH"), "unexpected error: {msg}");
            }
            other => panic!("expected ScriptError::Engine, got {other:?}"),
        }
    }

    #[test]
    fn empty_script_does_not_spawn_worker() {
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path())
            .with_bun_path("postino-definitely-nonexistent-bun-binary-12345");
        let pre = engine.run_pre("   \n  ", pre_ctx()).unwrap();
        assert_eq!(pre.request.method, "GET");
        let post = engine.run_post("", post_ctx(b"ok".to_vec())).unwrap();
        assert_eq!(post.response.body, b"ok");
    }

    #[test]
    fn warm_worker_reuses_process_and_isolates_runs() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path());

        let first = engine
            .run_post(
                "vars.set('pid', String(process.pid)); vars.set('hasRes', String(typeof res));",
                post_ctx(b"hello".to_vec()),
            )
            .unwrap();
        assert_eq!(first.script_error, None);

        let second = engine
            .run_pre(
                "vars.set('pid', String(process.pid)); vars.set('hasRes', String(typeof res));",
                pre_ctx(),
            )
            .unwrap();

        let pid1 = &first.vars.iter().find(|v| v.key == "pid").unwrap().value;
        let pid2 = &second.vars.iter().find(|v| v.key == "pid").unwrap().value;
        assert_eq!(pid1, pid2, "warm worker should reuse the same Bun process");
        assert_eq!(
            first.vars.iter().find(|v| v.key == "hasRes").unwrap().value,
            "object"
        );
        assert_eq!(
            second
                .vars
                .iter()
                .find(|v| v.key == "hasRes")
                .unwrap()
                .value,
            "undefined",
            "res from previous post run must not leak into a pre run"
        );
    }

    #[test]
    fn resolves_workspace_node_modules() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir.path().join("node_modules").join("postino-local-helper");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"postino-local-helper","main":"index.js"}"#,
        )
        .unwrap();
        fs::write(
            pkg_dir.join("index.js"),
            "module.exports = { greet: (name) => 'hello ' + name };",
        )
        .unwrap();

        let engine = BunScriptEngine::new(dir.path());
        let outcome = engine
            .run_pre(
                "const helper = require('postino-local-helper'); vars.set('msg', helper.greet('bun'));",
                pre_ctx(),
            )
            .unwrap();
        assert_eq!(outcome.vars, vec![KeyValue::new("msg", "hello bun")]);
    }

    #[test]
    fn preserves_and_mutates_binary_response_bytes_without_corruption() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path());
        // Invalid UTF-8 sequences and NUL bytes (simulating encrypted application/vnd.* payloads).
        let encrypted: Vec<u8> = vec![0x00, 0xFF, 0xFE, 0x80, 0xC3, 0x28, 0xDE, 0xAD, 0xBE, 0xEF];

        // Read-only inspection leaves raw bytes untouched.
        let untouched = engine
            .run_post(
                r#"
                const raw = res.bodyBytes;
                test("length matches", () => expect(raw.length).toBe(10));
                test("first and last byte", () => {
                    expect(raw[0]).toBe(0x00);
                    expect(raw[1]).toBe(0xFF);
                    expect(raw[9]).toBe(0xEF);
                });
                "#,
                post_ctx(encrypted.clone()),
            )
            .unwrap();
        assert_eq!(untouched.script_error, None);
        assert!(
            untouched.tests.iter().all(|t| t.passed),
            "{:?}",
            untouched.tests
        );
        assert_eq!(untouched.response.body, encrypted);
        assert_eq!(untouched.response.size, encrypted.len());

        // Mutating via Uint8Array preserves exact binary bytes (XOR transform).
        let mutated_bytes = engine
            .run_post(
                r#"
                const out = new Uint8Array(res.bodyBytes.length);
                for (let i = 0; i < res.bodyBytes.length; i++) {
                    out[i] = res.bodyBytes[i] ^ 0xAA;
                }
                res.setBody(out);
                res.setHeader("X-Decrypted", "true");
                res.headers.set("Content-Type", "application/vnd.decrypted");
                res.headers.remove("x-nonexistent");
                "#,
                post_ctx(encrypted.clone()),
            )
            .unwrap();
        assert_eq!(mutated_bytes.script_error, None);
        let expected_xor: Vec<u8> = encrypted.iter().map(|b| b ^ 0xAA).collect();
        assert_eq!(mutated_bytes.response.body, expected_xor);
        assert_eq!(mutated_bytes.response.size, expected_xor.len());
        assert_eq!(
            mutated_bytes.response.headers,
            vec![
                KeyValue::new("Content-Type", "application/vnd.decrypted"),
                KeyValue::new("X-Decrypted", "true"),
            ]
        );

        // Mutating via string updates body to UTF-8 bytes and updates size.
        let mutated_text = engine
            .run_post(
                r#"
                res.setBody('{"ok":true}');
                res.headers.remove("Content-Type");
                test("json parses new body", () => expect(res.json().ok).toBe(true));
                "#,
                post_ctx(encrypted),
            )
            .unwrap();
        assert_eq!(mutated_text.script_error, None);
        assert!(mutated_text.tests[0].passed);
        assert_eq!(mutated_text.response.body, br#"{"ok":true}"#);
        assert_eq!(mutated_text.response.size, 11);
        assert!(mutated_text.response.headers.is_empty());
    }

    #[test]
    fn captures_all_console_methods_and_ignores_stdout_noise() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path());
        let outcome = engine
            .run_pre(
                r#"
                process.stdout.write("raw stdout noise that must not break IPC\n");
                console.log("hello", 42);
                console.info("info msg");
                console.warn("warn msg");
                console.error("err msg");
                console.debug("debug msg");
                "#,
                pre_ctx(),
            )
            .unwrap();

        let levels_and_texts: Vec<(ConsoleLevel, &str)> = outcome
            .console
            .iter()
            .map(|c| (c.level, c.text.as_str()))
            .collect();
        assert_eq!(
            levels_and_texts,
            vec![
                (ConsoleLevel::Log, "hello 42"),
                (ConsoleLevel::Info, "info msg"),
                (ConsoleLevel::Warn, "warn msg"),
                (ConsoleLevel::Error, "err msg"),
                (ConsoleLevel::Log, "debug msg"),
            ]
        );
    }

    #[test]
    fn supports_env_req_util_and_error_reporting_parity() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path());

        let mut ctx = pre_ctx();
        ctx.env.push(KeyValue::new("BASE", "https://api.test"));
        let pre = engine
            .run_pre(
                r#"
                req.method = "POST";
                req.url = env.get("BASE") + "/items";
                req.headers.set("X-Token", util.base64Encode("secret"));
                req.body = util.urlEncode("a b");
                env.set("LAST_ID", util.uuid());
                env.set("TOKEN", "tok", "local");
                env.unset("BASE", "env");
                test("base64 roundtrip", () => {
                    expect(util.base64Decode(req.headers.get("x-token"))).toBe("secret");
                });
                "#,
                ctx,
            )
            .unwrap();
        assert_eq!(pre.request.method, "POST");
        assert_eq!(pre.request.url, "https://api.test/items");
        assert_eq!(pre.request.body, "a%20b");
        assert!(pre.tests[0].passed);
        assert_eq!(pre.env_changes.len(), 3);
        assert!(matches!(
            pre.env_changes[0],
            EnvChange::Set {
                ref key,
                scope: EnvScope::Session,
                ..
            } if key == "LAST_ID"
        ));
        assert_eq!(
            pre.env_changes[1],
            EnvChange::Set {
                key: "TOKEN".to_string(),
                value: "tok".to_string(),
                scope: EnvScope::Local,
            }
        );
        assert_eq!(
            pre.env_changes[2],
            EnvChange::Unset {
                key: "BASE".to_string(),
                scope: EnvScope::Env,
            }
        );

        // Invalid env scope throws in Bun too.
        let scope_err = engine
            .run_pre(r#"env.set("x", "1", "invalid");"#, pre_ctx())
            .unwrap_err();
        assert!(matches!(scope_err, ScriptError::Runtime { ref message, .. }
                if message.contains(r#"invalid env scope "invalid""#)));

        // Uncaught runtime error in pre aborts with Err.
        let pre_err = engine
            .run_pre("throw new Error('pre boom');", pre_ctx())
            .unwrap_err();
        assert!(
            matches!(pre_err, ScriptError::Runtime { ref message, .. } if message == "pre boom")
        );

        // Uncaught runtime error in post is reported in PostOutcome::script_error.
        let post = engine
            .run_post(
                "console.log('before'); throw new Error('post boom');",
                post_ctx(b"hi".to_vec()),
            )
            .unwrap();
        assert!(
            matches!(post.script_error, Some(ScriptError::Runtime { ref message, .. }) if message == "post boom")
        );
        assert_eq!(post.console.len(), 1);
        assert_eq!(post.console[0].text, "before");
    }

    #[test]
    fn timeout_kills_and_respawns_worker_cleanly() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path()).with_timeout(Duration::from_millis(300));

        let before = engine
            .run_pre("vars.set('pid', String(process.pid));", pre_ctx())
            .unwrap();
        let pid_before = &before.vars[0].value;

        let err = engine.run_pre("while (true) {}", pre_ctx()).unwrap_err();
        assert_eq!(err, ScriptError::Timeout);

        let after = engine
            .run_pre("vars.set('pid', String(process.pid));", pre_ctx())
            .unwrap();
        let pid_after = &after.vars[0].value;
        assert_ne!(
            pid_before, pid_after,
            "worker must be killed and respawned after timeout"
        );
    }

    #[test]
    fn crash_recovery_respawns_worker_cleanly() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path());

        let err = engine.run_pre("process.exit(1);", pre_ctx()).unwrap_err();
        assert!(matches!(err, ScriptError::Engine(_)));

        let recovered = engine.run_pre("vars.set('ok', 'yes');", pre_ctx()).unwrap();
        assert_eq!(recovered.vars, vec![KeyValue::new("ok", "yes")]);
    }

    #[test]
    fn missing_require_without_package_json_fails_fast_and_keeps_worker_healthy() {
        if !bun_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let engine = BunScriptEngine::new(dir.path()).with_timeout(Duration::from_secs(3));

        // Workspace has neither package.json nor node_modules.
        let started = Instant::now();
        let err = engine
            .run_pre(
                "const pkg = require('definitely-missing-pkg-xyz'); console.log(pkg);",
                pre_ctx(),
            )
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "missing require must fail fast without hanging"
        );
        match err {
            ScriptError::Runtime { message, .. } => {
                assert!(
                    message.contains("definitely-missing-pkg-xyz"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected ScriptError::Runtime, got {other:?}"),
        }

        // Warm worker stays alive and safely formats circular objects and Errors in console.*
        let follow_up = engine
            .run_pre(
                r#"
                const circular = { name: "loop" };
                circular.self = circular;
                console.log(circular);
                console.error(new Error("sample error"));
                vars.set("healthy", "true");
                "#,
                pre_ctx(),
            )
            .unwrap();
        assert_eq!(follow_up.vars, vec![KeyValue::new("healthy", "true")]);
        assert_eq!(follow_up.console.len(), 2);
        assert!(follow_up.console[0].text.contains("Circular"));
        assert_eq!(follow_up.console[1].text, "Error: sample error");
    }
}
