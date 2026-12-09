# AGENTS.md

Guidance for AI agents working on Postino. See `README.md` for the project overview.

The rules shared by every Rust desktop app (design first, stack, telaio, performance,
translations, logging, CLI, docs, releases, packaging, CI, testing) are imported below. This file
only adds what is specific to Postino, and wins where the two differ.

@~/.claude/rust/RULES.md

## Project

Postino is an open source, lightweight, native HTTP client (a Postman alternative) written in
Rust with the `gpui` crate. Target platforms: Linux, Windows and macOS. No login, no cloud:
requests are plain local files that the user may version with git or store anywhere.

## Decisions taken

- Name: **Postino**. Legal caveat: it is the Italian word for "postman". Do not use postman
  imagery or branding, and never present the tool as "Postman in Italian". Mentioning that it
  imports Postman collections is fine. Confirmed as final on 2026-10-03.
- Website: `postino.tanis.codes`, the landing page plus the APT and DNF repos.
- UI: close to Postman's layout (sidebar of collections, request editor, response viewer),
  without login and without online storage.
- Storage: local text files, one request per file, folders as collections. Must give clean git diffs.
- Request file format: custom plain text, extension `.postino`, one request per file. Inspired by
  `.http` but deliberately not compatible with it. Full spec in `docs/format.md`.
- Scripting: JavaScript on QuickJS via `rquickjs`, behind a `ScriptEngine` trait
  (`postino-script`). Two levels share the same Rust built-ins: template functions inline in
  `{{ }}` markers (`util.*`-equivalent, no script needed), and full `::: pre`/`::: post` scripts
  for anything more involved. See `docs/scripting.md`.
- Widgets: [`gpui-kit`](https://crates.io/crates/gpui-kit) 0.10.0 (gpui-pre 0.3.12). Since 0.9
  `KeyBinding::new` panics on the `secondary-` alias: bind `cmd-` on macOS and `ctrl-` elsewhere.
- Design system: [`telaio`](https://github.com/tanisperez/telaio) (#139), shared with Vano and
  Nastro. Its `telaio-ui` crate has the palette tokens, the gpui-kit theme builder, metrics, the
  Geist fonts and the standard components (buttons, modals, tabs, badges, key-value table, ...).
  Postino's own domain widgets
  (method badge, URL bar, env pill, variable chips, document tabs) and colors (methods, status
  codes, environments, `theme::PostinoColors`) stay here.
- MVP scope: HTTP methods (standard or custom), URL, query params, headers, body (json/text/
  xml/form/multipart), environments and variables, pre/post JavaScript scripts with `test()`/`expect()`,
  a response viewer, Postman collection import. The reasons behind these choices
  are in `docs/architecture.md`.
- Postman import (#210, #211, #212): Collection format v2.1 (v2.0 accepted when it parses the same),
  environment and globals exports, from files, pasted text, a folder or a `.zip`, through the import
  wizard OpenAPI uses. `pm.*` scripts are converted. See `docs/postman-import.md`.
- Bruno import (#213, #221, #222): `.bru` and OpenCollection YAML, through the same wizard and
  plan as Postman (`postino_format::bruno`). A Bruno folder never becomes the workspace, so `.bru`
  and `.postino` files never mix. Collection and folder scripts are dropped with a warning. See
  `docs/bruno-import.md`.
- An import's destination is a block of the wizard (#208): the workspace is created when the user
  confirms, never before. `views/import_destination.rs`.
- OpenAPI import (#201, #202): OpenAPI 3.1, 3.0 and Swagger 2.0, JSON or YAML (`serde_norway`),
  from a file, a URL, pasted text, a folder or a shallow clone of a Git repository, plus Backstage
  `catalog-info.yaml`, through a three step wizard. See `docs/openapi-import.md`.
- HTTP client: `ureq` 3 (blocking, rustls), run on GPUI's background executor. Servers that
  only offer outdated TLS (RSA key exchange, CBC, TLS 1.0 and 1.1) are retried with `native-tls`,
  with OpenSSL built in (`vendored`) on Linux so the binary does not depend on a `libssl` soname.
- OAuth 2.0 (#225, #226, #227): named profiles in `.postino/project.toml` (`[oauth.<name>]`),
  referenced by requests with `::: auth oauth2`. The token is obtained or renewed on Send, per
  workspace + profile + environment (+ overridden scope), kept in memory only (#228): never in
  the workspace, on disk or in a credential store. Authorization code uses PKCE and the system
  browser with a loopback listener (RFC 8252); implicit is not offered. See `docs/oauth.md`.
- License: Apache-2.0 (`LICENSE`, `license` in `[workspace.package]`). Permissive, compatible with
  GPUI, includes a patent grant and does not grant trademark rights. Contributor terms (CLA or
  DCO) are still undecided, ask before accepting external contributions.

## Pending decisions (ask before choosing)

These are to be settled in a dedicated planning session. Do not pick one silently.

- GitHub organization for the project (it lives under `tanisperez` for now).
- Language of the docs (currently English).

## Architecture

A Cargo workspace of ten small crates, UI kept thin, on top of telaio's crates. The reasons and conventions are in
`docs/architecture.md`; notes on `gpui-kit` pitfalls are in `docs/gpui-notes.md`. Dependency
direction (arrows mean "depends on"), no cycles, no crate depends on `postino-app`:

```
postino-app ──> postino-load ──> postino-runner ──> postino-script ──> postino-core
     │               │                  ├─────────> postino-http ────> postino-core
     │               │                  └─────────> postino-oauth ───> postino-http, postino-core
     │               └──> postino-http, postino-script, postino-core
     ├──────> postino-runner
     ├──────> postino-oauth (the token store and the browser sign-in)
     ├──────> postino-script (the script editors' autocompletion reads `postino_script::api`)
     ├──────> postino-workspace ─> postino-format ─> postino-core
     ├──────> postino-format (the Code snippet dialog renders `render_snippet` directly)
     └──────> postino-cli ──> postino-load, postino-runner, postino-workspace, postino-format,
                              postino-http, postino-oauth, postino-script, postino-core
```

From telaio: `postino-app` uses `telaio-ui` (design system and standard components),
`telaio-editor` and `telaio-syntax` (ted's text editor, for the response body and the code
snippet, #258; the grammars Postino highlights are features of `telaio-syntax` in the workspace
`Cargo.toml`), `telaio-update` (the in-app updater) and `telaio-git` (drives the installed `git` executable:
detection, discovery, status, stage, commit, branches, sync, log, diffs and shallow clones; blocking, no `gpui`,
shared with ted). Postino keeps its own git pieces in the app: `is_secret_file` (`*.local.env`)
in `state/git_sync.rs` and the `postino-auto:` prefix of automatic stashes in
`views/git/branches.rs`.

- `postino-core`: domain model (`Request`, `Method`, `Body`, ...) and `{{ }}` variable
  interpolation. No IO.
- `postino-format`: `.postino` and `.env` parse/serialize, Postman and OpenAPI import. No IO.
- `postino-workspace`: filesystem access, scans a folder, loads/saves requests and environments.
- `postino-script`: the `ScriptEngine` trait and its QuickJS implementation.
- `postino-http`: sends a resolved request with `ureq`, measures timing.
- `postino-oauth`: OAuth 2.0 tokens: grants, refresh, PKCE and the loopback listener, the token
  store (in memory), masked token requests for the console. No `gpui`.
- `postino-runner`: the pipeline, OAuth token, vars, pre script, interpolate, send, post script.
- `postino-load`: the load test engine, live metrics, run comparison and run history.
- `postino-cli`: the terminal commands that run without opening the window (#220): `-h/--help`,
  `-V/--version` and the console subcommands parsed with `clap` (`run`, `check`, `load`, `runs`, `report`, `list`, `env`, `import`, `snippet`,
  `completions`, `get`/`post`/... and `http`), which go through the same `Runner` pipeline as the
  app. No `gpui`, no display. `load` draws its dashboard with `ratatui`. What the console reuses
  from the app, the PDF and Markdown load test reports and the import wizard, comes through the
  `postino_cli::AppHooks` trait, which `main.rs` passes in (`cli_hooks.rs`).
  It also defines `IDENTITY`, the `telaio_app::AppIdentity` of Postino (name, `postino` slug, app
  id, version, `POSTINO` prefix, repository) that the app passes to every `telaio-app` piece.
  The version line, help header and footer, exit codes and Windows console attach come from
  `telaio_app::cli`. Adding a command is in the crate docs (`lib.rs`).
- `postino-app`: the `gpui` binary (`postino`). Only UI and glue. The glue every app repeats
  comes from telaio's `telaio-app` (`AppIdentity`, `logging` with `LogLevel`, `cli`, `language`,
  `number`, `paths`, `window` and the About header); see "Translations" and "Logging".

Icons come from `AllAssets` (the full Lucide catalog of `gpui_kit::assets::IconName`); the
smaller `Assets` only has gpui-component's curated subset, and any other icon renders empty.

## Testing

- The local `tiny_http` test server is behind `postino-http`'s `test-support` feature.
- Manual end-to-end checks: `make sample` starts the sample suite server and opens its workspace
  (`samples/workspace`, see "Sample suite"). Two environment variables are read at startup and do nothing when unset:
  `POSTINO_ENV=<name>` selects an environment (a name under `environments/`) before sending
  anything, and `POSTINO_AUTOSEND=<request id>` opens that request (a workspace-relative id, for
  example `auth/login.postino`) and sends it right away. `POSTINO_IMPORT=<paths>` (separated like
  `PATH`) opens the import wizard on those files, as a drop on the window does.

## Sample suite

`samples/` has a local Python server (standard library only, HTTP and HTTPS with several
certificate profiles) and a workspace of about 140 requests that exercise every feature. Run it
with `make sample-server` or `make sample`; details, endpoints and known gaps in
`docs/sample-suite.md`. `crates/postino-runner/tests/sample_suite.rs` runs the whole suite
against the server (it skips itself without Python 3). Every request must carry a `test()`, and a
new feature should get a request there.

## User documentation

Published at `postino.tanis.codes/docs/`, sources in `site/docs-src/pages/` (details in
`site/README.md`). Besides RULES §13: UI labels are the English strings of
`crates/postino-app/locales/`, the reference pages are `keyboard-shortcuts`, `settings`,
`file-format`, `script-api`, `command-line` and `files-and-folders`, and a change that also
touches a developer document in `docs/` (`format.md`, `scripting.md`, ...) keeps both in
agreement.

## Design system

The mockups live in an Artifact, not in the repository:
https://claude.ai/artifact/UMVPDGsmh2aGAd5DzzgkM1 (its pages are under `project/`, listed in
`project/compat.json`). A UI change is designed there first; read the page it names.

Colors, metrics, typography and layout of both themes are in `docs/design-system.md`. Read it before
changing any UI.

## Translations

RULES §9 applies. Decisions and glossary in `docs/i18n.md`. Specific to Postino:

- Locale files per area: `common`, `settings`, `request`, `response`, `shell`, `load_test`,
  `update`. `state/locale.rs` re-exports `telaio_app::language` and keeps `plural`.
- Strings cached outside `render` (input placeholders) are re-applied by `AppView::relocalize`.
- Also not translated: HTTP literals (methods, header names, MIME types) and the
  `POSTINO_OPEN=components` gallery.
- Numbers go through `state::number` (`telaio_app::number`), never in logs, snippets, run
  history JSON or number inputs.

## Performance

RULES §8 applies (found in the 2026-09-30 investigation, #32, #33, #34). Specific to Postino:

- Derived response data is cached under a tab id plus a generation counter, see
  `state/response_render.rs`.
- Big data to test with: a 5 MB JSON response, or `responses/large-15mb` of the sample suite (the
  body limit is a setting, 20 MB by default, `postino_http::DEFAULT_MAX_RESPONSE_SIZE`). Measure
  main thread CPU idle and while typing, and RSS with `MALLOC_ARENA_MAX=1` to compare builds,
  since the default allocator varies between runs.
- The response body uses telaio's editor (#258, 2026-11-16): a 15 MB JSON body costs about 56 MB
  of extra RSS in release, down from about 460 MB with gpui-kit's `InputState`; bodies over 4 MB
  are not highlighted. The request body and the scripts still use gpui-kit's editor.
- Expected memory on Linux: about 141 MB RSS at startup in release (2026-11-18, Mesa 26.2, #277),
  of which only about 19 MB is the app's own heap; the rest is shared libraries (Mesa's
  `libgallium` and `libLLVM`, about 64 MB) and the binary (about 36 MB). gpui's GPU memory
  (swapchain, two window-sized path textures, one with 4x MSAA) is not in RSS but lives in system
  RAM on integrated GPUs, and grows with the window size.
- gpui-base 0.6.6 had an input whose cursor blinked forever when its text was set while
  unfocused, re-rendering twice per second: the reason to re-check the idle rule after upgrades.

## Logging

RULES §11 applies (added in #36). Specific to Postino:

- Info: startup, workspace opened, one line per request sent from a tab, imports, load test start
  and end, settings changes. Debug: tabs, environments, saves and response render cache
  rebuilds. Trace: runner stage timings, request headers, one line per `AppView` render.
- Privacy: never log a body, a variable value, a query string or a sensitive header value. Use
  `postino_core::log_safe` (`url_for_log`, `header_value_for_log`) and
  `state::workspace_log::log_workspace_error`, since parse errors quote file lines.
- Load tests run `Runner::run` thousands of times: nothing per request in the runner or
  `postino-http` above Trace.

## Updater

In-app updater for macOS and Windows (#45) and Linux script installs (#234), and new version notices for other Linux copies (#184). The library is telaio's `telaio-update` (no gpui,
its `flow` module holds the gate, ready state and install decisions, unit tested); the app glue
is `state/update.rs` (Postino's `UPDATER` configuration, the build gate, the restart
confirmation) and `views/update.rs`. The feature exists only when built with `POSTINO_UPDATER=github`
and `Platform::current()` is `Some` (`state::update::updater_enabled`); nothing is `cfg`-gated by
OS, so it all compiles on Linux. Strings live in `locales/update.yml`. A portable Windows copy (the zip, no `unins000.exe` next to
the exe, `state::update::is_portable`, read once in `AboutInfo::detect`) never downloads or runs
the installer: its `ReadyUpdate` has no `path` and the UI opens the release page instead. On
Linux (`state::update::announces_only`), a copy the install script installed in a prefix the user
can write downloads the tarball and installs it with the `install.sh` the tarball ships, then
restarts; any other manual copy only announces, a script install under a root prefix by copying
the install command, and a package managed copy announces nothing at all
(`telaio_update::flow::is_package_managed`, checked once in `updater_enabled`).

## Releases

Version tags `vX.Y.Z` build and publish a GitHub release through
`.github/workflows/release.yml`. Steps, packages, distribution
channels and the updater are in `docs/releasing.md`.

Release notes live in `release-notes/X.Y.Z.md` (English Markdown), one file per version. The app
embeds the file of its own version for the What's new tab (#189) and the same file is the GitHub
release's `--notes-file`. Every user-visible change of a milestone adds its entry there, with its
issue as `#N`, in the same commit as the change, like the user documentation. A stable version
without its notes file fails `make test`.

## Commands

See `make help`. Main targets: `run`, `build`, `release`, `check`, `lint`, `format`, `test`.
