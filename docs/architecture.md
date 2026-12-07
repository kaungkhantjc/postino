# Architecture

How Postino is put together and why. For the project rules (working style, performance, logging)
read `AGENTS.md`; for the file format, `docs/format.md`; for scripting, `docs/scripting.md`; for
the look of the UI, `docs/design-system.md`.

The original planning documents (MVP, UI redesign, spikes, translations, releases) were removed once
executed and are kept in git history under the `plans-archive` tag
(`git show plans-archive:plans/mvp.md`).

## Principles

- **Plain local files.** One request per file (`.postino`), folders are collections, environments
  are `.env` files. Everything diffs cleanly in git. No login, no cloud, no telemetry.
- **A thin UI.** Everything except `postino-app` is plain Rust, testable with `cargo test`: no
  window, no GPU, no network other than a local test server. UI logic that can be plain Rust
  lives under `crates/postino-app/src/state/` with unit tests, and views only render and forward
  input.
- **Readable code over clever code.** Explicit types at public boundaries, small modules, doc
  comments on every public item, no macro magic of our own, no `unsafe` (forbidden by the
  workspace lints).
- **Lightweight.** No async runtime. An idle window does no work (see `AGENTS.md`, Performance).

## Crates

```
postino-app ──> postino-load ──> postino-runner ──> postino-script ──> postino-core
     │               │                  ├─────────> postino-http ────> postino-core
     │               │                  └─────────> postino-oauth ───> postino-http, postino-core
     │               └──> postino-http, postino-script, postino-core
     ├──────> postino-runner
     ├──────> postino-oauth (the token store and the browser sign-in)
     ├──────> postino-script
     ├──────> postino-workspace ─> postino-format ─> postino-core
     ├──────> postino-format
     └──────> postino-cli ──> postino-load, postino-runner, postino-workspace, postino-format,
                              postino-http, postino-oauth, postino-script, postino-core
```

No cycles, and no crate depends on `postino-app`. From [telaio](https://github.com/tanisperez/telaio),
`postino-app` also uses `telaio-ui` (design system and standard components), `telaio-update`
(the in-app updater), `telaio-git` (drives the installed `git` executable, shared with ted) and
`telaio-app` (the application shell: logging, language, numbers, paths,
window bootstrap and the About header), all shared with the other apps. `postino-cli` uses
`telaio-app` for the command line pieces.

| Crate | Responsibility |
| --- | --- |
| `postino-core` | Domain model (`Request`, `Method`, `Body`, `Environment`, ...), `{{ }}` variable interpolation and the built-in template functions. No IO. |
| `postino-format` | `.postino` and `.env` parse and serialize, code snippets (curl, fetch, Python requests, Postino CLI), Postman import. No IO. |
| `postino-workspace` | Filesystem access: creates new workspace folders (with the example request), scans a folder, loads and saves requests and environments, writes environment variables, detects the git branch, imports Postman collections to disk. |
| `postino-script` | The `ScriptEngine` trait, the default QuickJS sandbox (`rquickjs`), and the optional warm local `BunScriptEngine` (`bun_engine.rs` + `bun_worker.js`). |
| `postino-http` | Sends a resolved request with `ureq` 3 (blocking, rustls; native-tls for servers that only offer outdated TLS, with OpenSSL built in on Linux) and measures timing. |
| `postino-oauth` | OAuth 2.0: gets, renews and stores the token of a workspace profile (client credentials, password, refresh, authorization code with PKCE through a loopback listener), the token store (in memory, nothing survives the process), and the masked copy of every token request for the console. The browser part reaches the UI through the `SignInHandler` trait. No `gpui`. See `docs/oauth.md`. |
| `postino-runner` | The pipeline: OAuth token, variables, pre script, interpolate, send, post script. Also `preview`, which resolves a request without scripts or network. |
| `postino-load` | The load test engine, live metrics aggregation, the per request sample log, thresholds, time window statistics, run comparison, run history and the report exports (Markdown, PDF, CSV, JSON). |
| `postino-cli` | The terminal commands that run without opening the window (#220): `--help`, `--version` and the console subcommands parsed with `clap` (`run`, `check`, `load` with its `ratatui` dashboard, `runs`, `report`, `list`, `env`, `import`, `snippet`, `completions`, one-off requests with `get`/`post`/.../`http`), which send through the same `Runner` as the app. No `gpui` code of its own, no display needed. The PDF and Markdown load test reports and the import wizard come from the app through the `AppHooks` trait, which `main.rs` passes in (`postino-app/src/cli_hooks.rs`). The shared plumbing (version line, help header and footer, exit codes, console attach) is `telaio_app::cli`; this crate also holds Postino's `IDENTITY` (the bare version) and the version label shown to people, which adds the commit captured by `build.rs` to a `-dev` version. |
| `postino-app` | The `gpui` binary (`postino`). Only UI and glue. |

`postino-load` writes its own run history under `.postino/runs/` of the workspace. That is a
deliberate exception to "`postino-workspace` owns the filesystem": routing it through the
workspace crate would need a `workspace -> load -> runner` dependency edge.

## The run pipeline

`Runner::run_with_collections(&Request, &[CollectionSettings], &Environment, &mut SessionEnv) -> RunResult`
(with `Runner::run` passing an empty collection slice):

0. Resolve effective auth through the enclosing collection chain (`Auth::Inherit` walks innermost to
   outermost). For an `oauth2` auth, get the token of its profile (`postino_oauth::ensure_token`): reuse a
   valid one, refresh an expired one, or run the grant. A failure stops the run
   (`FailedStage::Auth`) before the pre script, which has no network.
1. Merge collection headers and variables (outermost to innermost; request headers win by
   case-insensitive name) and build the variable scope (`vars.set`, session overrides,
   collection variables, active environment).
2. Run the pre scripts in order (outermost collection -> innermost collection -> request), skipping
   empty scripts, and apply their mutations to the request and `SessionEnv`.
3. Interpolate into a `ResolvedRequest`: only enabled entries, final URL with the query appended.
4. Send it with `postino-http`. A 4xx or 5xx status is a normal response, not an error.
5. Run the post scripts in order (outermost collection -> innermost collection -> request), apply
   response mutations (body and headers) and environment changes to `Response` and `SessionEnv`,
   and record any `"local"`/`"env"` scoped changes in `RunResult::persisted_env_changes` so
   `postino-app` and `postino run` can persist them to disk outside `postino-runner`.
6. Return everything the UI needs to render (response, tests, console lines, warnings), plus the
   stage that failed, if any.

`postino-app` caches non-empty `.collection.postino` settings in `AppState::collections` (keyed by
folder id, with a monotonic `collections_generation` counter) so `render` never reads collection
files from disk.

An exception in the pre script aborts the run before sending. An exception in the post script is
reported and the response is still shown. Unknown variables are left untouched and reported as
warnings.

Request and response data crossing crate boundaries is plain owned data from `postino-core`. No
`rquickjs`, `ureq` or `gpui` types appear in a public API outside their own crate.

## Scripting runtimes

Scripts run behind the `ScriptEngine` trait. The default `QuickJsEngine` runs on QuickJS with a
fresh runtime and context per run and no state shared between runs: no network, no filesystem, no
timers, no module loader, and a 32 MiB memory limit. An optional `BunScriptEngine` spawns one
persistent warm `bun` subprocess per workspace root (`current_dir` set to the workspace) over an
authenticated loopback TCP channel with binary framing, allowing `require()`, top-level `await`,
and workspace `node_modules` (unsandboxed). Both engines enforce the configured
`script_timeout_secs` (5 seconds by default). `postino-app` caches the active
`Arc<dyn ScriptEngine>` in `AppState` keyed by `(workspace_root, script_runtime,
script_timeout_secs)` so the warm Bun worker is reused across requests and load tests and dropped
cleanly when the workspace or setting changes or the app exits. The JS-facing API (`expect`, `test`,
header helpers) lives in an embedded `prelude.js` shared by both engines. The full API is in
`docs/scripting.md`.

Template functions inside `{{ }}` (`{{ uuid() }}`) and `util.*` in scripts are backed by the same
Rust functions in `postino-core::functions`, so both levels always behave identically.

## The load test

The load test engine uses one OS thread per virtual user, because `ureq` is blocking. Shared
state is a handful of atomics (stop flag, active users) and one mutex-protected aggregator that
each user locks briefly to record a sample. There are no channels and no async runtime. The UI
polls a snapshot while a run is active; stopping works by an atomic flag that every wait checks
in short sleeps. With "Reuse connections" on (the default), each user sends through a
`postino_http::Client` of its own (`Runner::run_with`), whose `ureq` agent keeps the connection
open between requests; a shared one would not do, since `ureq` keeps at most 3 idle connections
per host in a pool. Off, it calls `Runner::run`, which opens a new connection per request, as a
normal send from a tab does. Finished runs are saved in `<workspace>/.postino/runs/` as `<NNNN>.json` (the `RunRecord`: config
summary, thresholds, snapshot) and `<NNNN>.samples.csv.gz` (the sample log). The workspace scanner
skips hidden folders, so the history never shows up as a collection.

Results v2 (#155 to #158) added these pieces to `postino-load`:

- `samples.rs`: `SampleLog`, one 28 byte `Copy` `SampleRecord` per completed request (time, virtual
  user, target, status, latency, size, error) plus an interned URL table. The aggregator fills it
  while the run goes. It is saved as gzipped CSV by `history::save_samples` and read back with
  `history::load_samples`; a run saved before it existed has no file and still loads.
- `metrics.rs`: `LoadSnapshot.series` has p50, p90, p95, p99 and the active virtual users for each
  second, and `error_examples` keeps the first error of each status (160 characters of body).
- `window.rs`: `window_stats` computes the figures, histogram, statuses (overall and per request),
  per request statistics and error groups of a range of whole seconds from the log, which is how a
  selected chart window filters everything. The app runs it on the background executor and caches
  it.
- `latency.rs`: `latency_view` computes the Latency tab from the log: each request's percentiles,
  its latency by percentile curve (61 points from the fastest response to p99.9) and a histogram
  stacked by request, linear with round bin widths or log with fixed bins, for all requests or one.
  Errors are left out unless asked for. The app runs it in the background, keyed by the window and
  the tab's controls, only while the Latency tab is shown.
- `threshold.rs`: `Threshold`, `ThresholdMetric` (p50, p95, p99, error rate as upper bounds,
  requests per second as a lower bound) and `evaluate`. Thresholds never stop a run; they are saved
  in the `RunRecord` and give the verdict.
- `export/`: `report.rs` is a plain `Report` (texts already formatted and translated by
  `postino-app/src/state/load_report.rs`, so the interface language rule lives in the app),
  rendered by `markdown.rs` and `pdf.rs` (`krilla`, A4, vector charts, Geist fonts passed in by
  the app). `csv.rs` and `json.rs` take the data directly and always use English names.

## Files Postino writes

| File | Content |
| --- | --- |
| `<config dir>/postino/settings.toml` | User settings, applied live, no Save button. On Linux `~/.config/postino/settings.toml`. |
| `<config dir>/postino/recent-workspaces.txt` | One absolute path per line, most recent first, at most 10. |
| `<workspace>/.postino/runs/<NNNN>.json` | Load test history: configuration, thresholds and metrics of a run. |
| `<workspace>/.postino/runs/<NNNN>.samples.csv.gz` | Every request of that run, gzipped CSV. Absent for runs saved by older versions. |
| `<workspace>/environments/<name>.env` | Versioned environment values. |
| `<workspace>/environments/<name>.local.env` | Secrets, merged over the `.env`, meant to be ignored by git (`*.local.env`). |
| Logs | See `AGENTS.md`, Logging. |

## Conventions

- **Errors:** `thiserror` enums in library crates, `anyhow` only in `postino-app`. No `unwrap()`
  or `expect()` outside tests, except for truly impossible states, with a comment saying why.
- **Lints:** `[workspace.lints]` sets clippy `all`, `unwrap_used` and `expect_used` to warn
  (`make lint` turns warnings into errors) and forbids `unsafe_code`. Tests may allow the first
  two at module level.
- **Dependencies:** versions live once in `[workspace.dependencies]` and crates use
  `dep.workspace = true`. Do not add a dependency without a clear reason; prefer small,
  maintained crates. Never mix two `gpui` versions in the tree: `cargo tree -d --depth 0 | grep
  gpui` must stay empty.
- **Tests:** libraries use fixtures and round-trip tests (`serialize(parse(text)) == text`); HTTP
  tests use a local `tiny_http` server; nothing touches the internet. See `AGENTS.md`, Testing.
- **Writing:** no em dash anywhere (code, comments, docs, translations).
- **Releases:** see `docs/releasing.md`. **Translations:** see `docs/i18n.md`. **Working with
  `gpui-kit`:** see `docs/gpui-notes.md`.

## Decisions and their reasons

| Decision | Why |
| --- | --- |
| Own `.postino` format, not `.http` | Inspired by `.http` but deliberately not compatible: Postino needs sections for scripts, docs and typed bodies, and a strict spec with a round-trip guarantee keeps git diffs clean. |
| JavaScript on QuickJS | JavaScript is what users of other HTTP clients already write in scripts, and QuickJS is small, embeddable and sandboxable. It sits behind a trait so the engine can change. |
| `ureq` 3, blocking | Lightweight, no `tokio`. Requests run on `gpui`'s background executor, load tests use one thread per user. |
| Two levels of dynamic values | Template functions cover the common case with no script (`{{ uuid() }}`). Scripts cover anything more involved. Both use the same Rust built-ins. |
| Environments as `.env` files | Trivial to read and diff, and `.local.env` gives secrets a place that git can ignore. |
| One Rust palette for both themes | Colors are written once (telaio's `Tokens`, plus the method colors in `theme/palette.rs`) and the `gpui-kit` theme JSON is derived from them at startup, so there is no second copy to keep in sync. |
| Fonts bundled in the binary | Geist and Geist Mono (SIL OFL 1.1) so the look does not depend on what the OS has installed. |
| `rust-i18n` for translations | `gpui-component` already ships it, so it adds no second i18n system. See `docs/i18n.md`. |

## Out of scope for now

Each item is tracked as a GitHub issue:

- OAuth 2.0 (#15)
- Multipart bodies and file uploads (#51), cookie jar UI (#52)
- WebSocket (#53), GraphQL UI (#54), gRPC (#55)
- Collection runner (#56), command line interface (#57)
- `pm.*` compatibility shim for imported Postman scripts (#58)
- Request history (#59), persisting environment values set by scripts (#60)
- Shared script code between requests (#61), custom ordering in the sidebar (#62)
- Creating a body from a pre script when the request has none (#63)
- Signing and notarizing the macOS app (#46)
