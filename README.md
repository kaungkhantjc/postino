# Postino

[![Latest release](https://img.shields.io/github/v/release/kaungkhantjc/postino)](https://github.com/kaungkhantjc/postino/releases/latest)
[![Build](https://img.shields.io/github/actions/workflow/status/kaungkhantjc/postino/build.yml?branch=main&label=build)](https://github.com/kaungkhantjc/postino/actions/workflows/build.yml)
[![License](https://img.shields.io/github/license/kaungkhantjc/postino)](LICENSE)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20macOS-blue)](#install)

A standalone fork of [tanisperez/postino](https://github.com/tanisperez/postino): a lightweight, native, open source HTTP client written in Rust with GPUI, without accounts, telemetry or cloud storage.
Your requests live as plain files on your disk, and you decide where they go: git, a shared
folder, or nowhere else. Coming from Postman? Postino imports your collections and environments.

## Fork highlights

- **`:name` path variables:** Highlighted directly in the URL bar and automatically synced to a **Path Variables** group in the **Params** tab (`::: path`).
- **Warm Bun script runtime:** Optional local Bun runtime in **Settings > Requests** (alongside QuickJS) with a warm process pool for `require()` and workspace `node_modules`.
- **Mutable response & binary `bodyBytes`:** Post-response scripts can read binary `res.bodyBytes` and modify `res.body` / `res.headers` (e.g. custom decompression or decryption).
- **Collection inheritance (`.collection.postino`):** Define shared headers, variables, auth, and `pre`/`post` scripts on folders for child requests.
- **Persistent script environment scopes:** Save variables from scripts into `session`, `env` (`.env`), or `local` (`.local.env`).
- **Tree-sitter JS autocompletion:** Built-in API and local symbol completion in the script editors.
- **Built-in MCP server (`postino mcp` / `postino-mcp`):** Local STDIO [Model Context Protocol](docs/mcp.md) server for AI agents to manage environments, collections, and requests, execute requests, and sync live with the open GUI.

[Website](https://postino.tanis.codes) · [Download](https://postino.tanis.codes/install.html) ·
[Documentation](#documentation)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/img/hero-dark.webp">
  <img src="site/img/hero-light.webp" alt="The Postino window: a sidebar with request folders, a GET request to a books API and its JSON response.">
</picture>

> Status: verified on Linux and macOS. The Windows build has not been verified yet.

Scripts and tests in JavaScript, before and after each request:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/img/scripts-dark.webp">
  <img src="site/img/scripts-light.webp" alt="A request with a post response script and its passing tests.">
</picture>

Environments with their variables, secrets kept apart in a gitignored `.local.env` file:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/img/environments-dark.webp">
  <img src="site/img/environments-light.webp" alt="The environment editor: the staging variables, two of them stored in the gitignored local file and masked.">
</picture>

Git built in: review what changed in each request, stage it, commit, push and pull without
leaving the window:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/img/git-dark.webp">
  <img src="site/img/git-light.webp" alt="The Source Control panel: the changed requests and environments, one of them staged with a commit message, and the side by side diff of books/list.postino.">
</picture>

## Load testing

Point a load test at a request or a whole folder, with the same environments and scripts. Watch
requests per second and latency live, set p95 or error rate goals the run must meet, compare it
with an earlier run, and dig into every request it made. Then export it as a PDF report, Markdown,
CSV or JSON. [Watch the video](https://postino.tanis.codes/#load-testing):

<a href="https://postino.tanis.codes/#load-testing">
  <img src="site/video/loadtest-poster.webp" alt="A finished load test in Postino: KPIs compared with the previous run, a passed p95 goal and a window selected on the performance over time chart. Links to the video on the website.">
</a>

The latency of every request, compared with the previous run on the same scale:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="site/img/loadtest-latency-dark.webp">
  <img src="site/img/loadtest-latency-light.webp" alt="The Latency tab: the latency distribution compared with the previous run and the percentiles of each request.">
</picture>

A PDF report ready to attach to a ticket or a pull request:

<img src="site/img/report.webp" width="480" alt="The first page of a PDF load test report: the verdict, the KPIs and the performance over time chart.">

## Install

Download the Windows installer or portable zip, or the Linux packages from the
[latest release](https://github.com/kaungkhantjc/postino/releases/latest) (macOS builds can be
compiled locally from source below if a macOS GitHub runner is unavailable). On Linux, you can also
install from the upstream signed repositories or build from source:

```
# Debian and Ubuntu
sudo curl -fsSLo /etc/apt/keyrings/postino.asc https://postino.tanis.codes/postino.asc
echo "deb [signed-by=/etc/apt/keyrings/postino.asc] https://postino.tanis.codes/apt stable main" \
    | sudo tee /etc/apt/sources.list.d/postino.list
sudo apt update && sudo apt install postino

# Fedora
sudo curl -fsSLo /etc/yum.repos.d/postino.repo https://postino.tanis.codes/rpm/postino.repo
sudo dnf install postino

# Any distribution, for your user under ~/.local (run again to update)
curl -fsSL https://postino.tanis.codes/install.sh | bash
```

The builds are not code signed yet. See
[first launch](https://postino.tanis.codes/install.html#first-launch) if macOS or Windows asks before opening
Postino.

## Building from source

Install Rust with [`rustup`](https://rustup.rs). The toolchain version is pinned in
`rust-toolchain.toml` and installed on the first build. Then install the system dependencies for
your platform:

- **Linux** (Debian and Ubuntu package names):

  ```
  sudo apt install build-essential pkg-config cmake libfontconfig-dev libfreetype-dev \
      libwayland-dev wayland-protocols libxkbcommon-dev libxkbcommon-x11-dev \
      libx11-xcb-dev libxcb1-dev libvulkan-dev
  ```

- **macOS**: Xcode, with its command line tools.
- **Windows**: the Visual Studio Build Tools with the "Desktop development with C++" workload.

Build and run:

```
git clone https://github.com/kaungkhantjc/postino.git
cd postino
cargo run                    # debug build
cargo build --release        # optimized binary in target/release/postino
cargo test --all-targets     # run the tests
```

On Linux and macOS the `Makefile` wraps the usual commands (`make run`, `make release`,
`make test`, `make lint`, ...). On Linux, `make install` builds and installs Postino for your
user under `~/.local`, with its menu entry and icons, `make install-latest` installs the latest
release instead, and `make uninstall` removes either. `make sample` starts a local test server and
opens a workspace of about 140 requests that exercise every feature. Run `make help` for the full
list.

## Documentation

The user guide is at <https://postino.tanis.codes/docs/>. Good places to start:

- [Quick start](https://postino.tanis.codes/docs/quick-start.html): a first workspace, request
  and environment.
- [Importing from Postman](https://postino.tanis.codes/docs/postman-import.html): collections and
  environments exported from Postman.
- [Scripts and tests](https://postino.tanis.codes/docs/scripting.html): pre-request and
  post-response scripts, with the full [Script API](https://postino.tanis.codes/docs/script-api.html).
- [File format](https://postino.tanis.codes/docs/file-format.html): how requests, collections and
  environments are stored.
- [Working with git](https://postino.tanis.codes/docs/git.html): keeping requests in git next to your
  code.

To report a bug or work on the code, see
[Contributing](https://postino.tanis.codes/docs/contributing.html). The developer documents live
in [`docs/`](docs): the [architecture](docs/architecture.md), the format and scripting
implementation references ([`format.md`](docs/format.md), [`scripting.md`](docs/scripting.md)),
the [MCP server guide](docs/mcp.md), and [releasing](docs/releasing.md).

## Built with

- [Rust](https://www.rust-lang.org) and [gpui-kit](https://crates.io/crates/gpui-kit), the
  components for the [GPUI](https://www.gpui.rs) UI framework.
- [telaio](https://github.com/tanisperez/telaio), the design system and standard components
  Postino shares with its sibling apps: palette, theme, fonts, buttons, modals and the rest.

## License

Copyright 2026 Estanislao Pérez Nartallo.

Postino is licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE).
