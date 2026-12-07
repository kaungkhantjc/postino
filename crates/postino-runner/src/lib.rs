//! The request execution pipeline: build the variable scope, run the pre script, interpolate,
//! send the request, run the post script, and collect the result.
//!
//! See `docs/architecture.md` for the pipeline. The single entry point is [`Runner::run`], which never fails:
//! every kind of failure is reported inside the returned [`RunResult`] instead of a top-level
//! `Result` (see [`RunResult::failed_stage`]).
#![warn(missing_docs)]

mod inherit;
mod preview;
mod resolve;
mod result;
mod runner;
mod script_bridge;
mod session_env;

pub use postino_http::{Client, HttpError, InvalidCertificates, SendOptions};
pub use postino_script::ScriptEngine;
pub use preview::{
    Preview, UnknownVariable, UsedVariable, VariableLocation, preview, preview_with_collections,
    used_variables, used_variables_with_collections,
};
pub use result::{FailedStage, RunResult};
pub use runner::{OAuthConfig, Runner, SNIPPET_TOKEN_PLACEHOLDER};
pub use session_env::SessionEnv;
