//! The `ScriptEngine` trait and its QuickJS implementation, used to run the `::: pre` and
//! `::: post` JavaScript sections of a `.postino` request in a sandboxed runtime.
//!
//! See `docs/scripting.md` for the full script API and sandboxing rules. In short: a
//! fresh QuickJS runtime and context are created for every single run, with a 32 MiB memory
//! limit and a 5 second wall-time limit, no module loader, no `fetch`, no timers and no other
//! host access beyond the `req`, `res`, `vars`, `env`, `test`, `expect`, `console` and `util`
//! globals `prelude.js` defines. Every public type in this crate is plain owned data: no
//! `rquickjs` type is ever exposed.
#![warn(missing_docs)]

pub mod api;
mod bun_engine;
mod engine;
mod error;
mod noop;
mod quickjs_engine;
mod types;
mod wire;

pub use bun_engine::BunScriptEngine;
pub use engine::ScriptEngine;
pub use error::ScriptError;
pub use noop::NoopEngine;
pub use quickjs_engine::QuickJsEngine;
pub use types::{
    EnvChange, EnvScope, PostContext, PostOutcome, PreContext, PreOutcome, ScriptRequest,
    ScriptResponse,
};

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Default per-script execution timeout in seconds.
pub const DEFAULT_SCRIPT_TIMEOUT_SECS: u64 = 5;

/// Valid range for the per-script execution timeout, in seconds.
pub const SCRIPT_TIMEOUT_SECS_RANGE: RangeInclusive<u64> = 1..=120;

/// Which JavaScript runtime executes `::: pre` and `::: post` scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptRuntime {
    /// Embedded QuickJS sandbox (default).
    #[default]
    QuickJs,
    /// Persistent local Bun worker running in the workspace root.
    Bun,
}

impl ScriptRuntime {
    /// Every supported runtime, in display order.
    pub const ALL: [ScriptRuntime; 2] = [ScriptRuntime::QuickJs, ScriptRuntime::Bun];

    /// Parses a runtime name (`"quickjs"` or `"bun"`), case-insensitive.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "quickjs" => Some(Self::QuickJs),
            "bun" => Some(Self::Bun),
            _ => None,
        }
    }
}

/// Builds a [`ScriptEngine`] for `runtime` with `timeout`. For [`ScriptRuntime::Bun`], the worker
/// uses `workspace_root` (or the current directory when `None`) as its working directory.
pub fn build_engine(
    runtime: ScriptRuntime,
    workspace_root: Option<&Path>,
    timeout: Duration,
) -> Arc<dyn ScriptEngine> {
    match runtime {
        ScriptRuntime::QuickJs => Arc::new(QuickJsEngine::new().with_timeout(timeout)),
        ScriptRuntime::Bun => {
            let root = workspace_root.map_or_else(
                || std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                Path::to_path_buf,
            );
            Arc::new(BunScriptEngine::new(root).with_timeout(timeout))
        }
    }
}
