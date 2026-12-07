//! Parsing and serialization of the `.postino` request file format and of `.env` environment
//! files. Pure, no filesystem or network access: every function takes and returns plain strings
//! or `postino-core` types, and the caller (`postino-workspace`) does the actual file IO.
//!
//! See `docs/format.md` for the full format specification.
//!
//! The `postman` module (Postman collection import, see `docs/postman-import.md`) maps Postman collection
//! and environment exports into the same `postino-core` types, pure JSON in, plain data out.
//!
//! The `openapi` module (OpenAPI and Swagger import, see `docs/openapi-import.md`) reads OpenAPI
//! 3.1, 3.0 and Swagger 2.0 specs, JSON or YAML, into the same `postino-core` types.
//!
//! The `curl` module reads a curl command line into a request (`postino import curl`).
//!
//! The `snippet` module turns a resolved request into copyable code (curl, JavaScript `fetch`,
//! Python `requests`) for the UI's "Code" action.
//!
//! The `semantic_diff` module compares two versions of a `.postino` file part by part (method and
//! URL, headers, query, auth, body, scripts, docs) for the diff tab's "Request" mode.
//! The `bruno` module imports Bruno collections, `.bru` or OpenCollection YAML, into the same plan
//! as a Postman import (see `docs/bruno-import.md`).
//!
//! The `project` module reads and writes the workspace configuration file, `.postino/project.toml`.
//! The `highlight` module colors `.postino`, `.env`, JSON and JavaScript text a line at a time for
//! the diff tab.
#![warn(missing_docs)]

mod format;
mod script_convert;
mod semantic_diff;

pub mod bruno;
pub mod collection;
pub mod curl;
pub mod env;
pub mod highlight;
pub mod oauth_import;
pub mod openapi;
pub mod postman;
pub mod project;
pub mod snippet;

pub use format::{ParseError, ParseErrorKind, parse, serialize};
pub use semantic_diff::{
    DiffRow, DiffRowKind, PartDiff, PartSummary, RequestDiff, RequestDiffError, RequestPart,
    RowNote, diff_requests,
};
