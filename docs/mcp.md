# Model Context Protocol (MCP) Server

Postino ships a lightweight, local STDIO MCP server (`postino-mcp`) so AI agents (Google
Antigravity, Claude Code, OpenAI Codex, and other MCP clients) can manage local Postino
workspaces and execute requests directly without accounts, cloud sync, or a separate HTTP engine.

## Entry points

Both entry points invoke the same `postino_mcp::run_stdio()` server over standard input and output:

- **Via the main binary:** `postino mcp`
- **Standalone headless binary:** `postino-mcp` (built from `crates/postino-mcp` with zero GUI/GPUI dependencies)

`stdout` is reserved exclusively for MCP JSON-RPC frames; all errors and diagnostics go to `stderr`.

### Example MCP client configuration

```json
{
  "mcpServers": {
    "postino": {
      "command": "postino",
      "args": ["mcp"]
    }
  }
}
```

Or using the standalone binary:

```json
{
  "mcpServers": {
    "postino": {
      "command": "postino-mcp"
    }
  }
}
```

## Tool overview

Every tool accepts an absolute `workspace_root` path.

### Environments (`.env` and `.local.env`)
- `list_environments`: Lists environments in workspace order (respecting `.postino/project.toml`).
- `get_environment`: Returns `base` and `local` layers. Local secrets are masked as `***` unless `include_secrets: true`.
- `create_environment`: Creates `environments/<name>.env` with optional initial `base`/`local` variables.
- `update_environment`: Applies ordered `set`, `unset`, and `rename` edits across `base` and `local`, preserving comments and untouched lines.
- `rename_environment`: Renames both `.env` and `.local.env` and updates `.postino/project.toml`.
- `delete_environment`: Permanently removes both files (`confirm: true` required).

### Collections (folders and `.collection.postino`)
- `list_collections`: Lists collection folders (excluding `environments`, `node_modules`, `target`, `.git`, `.postino`, and other hidden folders).
- `get_collection`: Returns verbatim `.collection.postino` content (if present) plus parsed metadata.
- `create_collection`: Creates a collection folder with optional validated native `.collection.postino` config.
- `update_collection`: Validates and saves native `.collection.postino` config (empty config removes the file).
- `rename_collection`: Renames a collection folder within its parent.
- `delete_collection`: Recursively deletes a collection folder and all nested requests/subfolders (`confirm: true` required; blocks workspace root and system folders).

### Requests (`.postino`)
- `list_requests`: Lists `.postino` requests, optionally filtered by `folder_id`.
- `get_request`: Returns verbatim `.postino` content, parsed metadata, and ancestor `collection_chain`.
- `create_request`: Creates a `.postino` file with optional validated native content.
- `update_request`: Validates and atomically saves native `.postino` content.
- `rename_request`: Renames a `.postino` file within its parent folder.
- `delete_request`: Permanently removes a `.postino` file (`confirm: true` required).

### Execution
- `execute_request`: Runs a single `.postino` request through `postino-runner` (`Runner::run_with_collections`) with OAuth 2.0 (`NoSignIn`, in-memory `MemoryStore`), collection inheritance, pre/post scripts, HTTP, tests, console logs, and persisted `env`/`local` script updates.
  - **Script runtime:** Defaults to Postino's saved GUI `script_runtime` and `script_timeout_secs` in `<OS config dir>/postino/settings.toml` (falling back to QuickJS). Optional per-call `runtime` (`"quickjs"` or `"bun"`) overrides only that call.
  - **Response body modes:** Post-scripts and tests always see the full HTTP response (bounded by `max_response_mb`). MCP output truncation happens afterward: `body_mode: "preview"` (default) returns up to 256 KiB with UTF-8 boundary safety; `body_mode: "full"` returns the complete body. Binary bodies are returned as base64 with `body_encoding: "base64"`, alongside `body_truncated`, `total_bytes`, and `returned_bytes`.
  - **Session state:** `SessionEnv` is preserved per `(workspace_root, env)` across calls in the same MCP session and cleared when `reset_session: true`.

## Security model

- **Workspace confinement:** Every `workspace_root` must be an absolute, existing, non-root directory (canonicalized with `dunce`). Relative ids are validated against traversal (`..`), dangling symlinks, symlink escapes outside the workspace, and reserved/system folders (`.git`, `.postino`, `environments`, `node_modules`, `target`).
- **Secret masking:** `get_environment` masks `.local.env` values by default (`include_secrets: false`). `execute_request` redacts query strings and sensitive headers in `resolved_request` and logs via `postino_core::log_safe`.
- **Destructive deletes:** `delete_environment`, `delete_collection`, and `delete_request` require explicit `confirm: true`.
- **Script runtime trust boundary:** `quickjs` runs in an isolated 32 MiB sandbox with no host filesystem or network access. `bun` runs in a persistent local worker in the workspace root with **unsandboxed** local filesystem, network, and `node_modules` access.

## Live GUI synchronization

When the Postino desktop app has the same workspace open, `postino-app`'s recursive `WorkspaceWatcher` (`notify` with 300 ms debouncing) automatically detects MCP's atomic file changes:

- Refreshes the sidebar tree, `.collection.postino` cache, environments, and OAuth profiles (`.postino/project.toml`).
- Automatically reloads clean open request, collection, and environment tabs.
- Never overwrites unsaved edits in dirty tabs: instead displays a nonblocking conflict banner (**Reload from disk** / **Keep mine**, or **Keep open** / **Close tab** if deleted).
