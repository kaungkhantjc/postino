//! End-to-end MCP JSON-RPC protocol tests exercising `PostinoMcpServer` over an in-memory
//! `tokio::io::duplex` transport (same framing as STDIO, without spawning external processes).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;

use postino_http::test_support::{StubResponse, TestServer};
use postino_mcp::PostinoMcpServer;
use pretty_assertions::assert_eq;
use rmcp::ServiceExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct DuplexClient {
    reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
    writer: tokio::io::WriteHalf<DuplexStream>,
    next_id: u64,
}

impl DuplexClient {
    fn new(stream: DuplexStream) -> Self {
        let (read_half, write_half) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            next_id: 1,
        }
    }

    async fn send_json(&mut self, value: &Value) {
        let mut line = serde_json::to_string(value).expect("serialize request");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write frame");
        self.writer.flush().await.expect("flush frame");
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.send_json(&req).await;

        let mut line = String::new();
        let n = self.reader.read_line(&mut line).await.expect("read frame");
        assert!(
            n > 0,
            "server closed transport before responding to {method}"
        );
        let resp: Value = serde_json::from_str(&line).expect("parse response json");
        assert_eq!(resp["id"], json!(id));
        resp
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.send_json(&msg).await;
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> (bool, Value) {
        let resp = self
            .request(
                "tools/call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
            .await;
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error for {name}: {resp}"
        );
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool text content");
        let parsed: Value = serde_json::from_str(text).expect("tool JSON text");
        (is_error, parsed)
    }
}

async fn start_server() -> (DuplexClient, tokio::task::JoinHandle<()>) {
    let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
    let server_handle = tokio::spawn(async move {
        let server = PostinoMcpServer::new();
        let running = server.serve(server_stream).await.expect("serve duplex");
        let _ = running.waiting().await;
    });
    let mut client = DuplexClient::new(client_stream);

    // MCP initialize handshake.
    let init = client
        .request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }),
        )
        .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "postino-mcp");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    client.notify("notifications/initialized", json!({})).await;

    (client, server_handle)
}

#[tokio::test]
async fn initialize_and_tools_list_expose_all_19_tools_with_schemas() {
    let (mut client, server_handle) = start_server().await;

    let listed = client.request("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 19);

    let names: BTreeSet<&str> = tools
        .iter()
        .map(|tool| {
            assert!(
                tool["inputSchema"].is_object(),
                "tool {} missing inputSchema",
                tool["name"]
            );
            assert!(
                tool["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "tool {} missing description",
                tool["name"]
            );
            tool["name"].as_str().expect("tool name")
        })
        .collect();

    let expected: BTreeSet<&str> = [
        "list_environments",
        "get_environment",
        "create_environment",
        "update_environment",
        "rename_environment",
        "delete_environment",
        "list_collections",
        "get_collection",
        "create_collection",
        "update_collection",
        "rename_collection",
        "delete_collection",
        "list_requests",
        "get_request",
        "create_request",
        "update_request",
        "rename_request",
        "delete_request",
        "execute_request",
    ]
    .into_iter()
    .collect();
    assert_eq!(names, expected);

    drop(client);
    server_handle.await.expect("server shutdown");
}

#[tokio::test]
async fn tools_call_end_to_end_crud_masking_execution_and_security() {
    let server = TestServer::start();
    let http_handle = server.serve(|captured| {
        let ok = captured
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-api-key") && v == "secret-42");
        if ok {
            StubResponse::new(200)
                .with_header("Content-Type", "application/json")
                .with_body(r#"{"hello":"mcp"}"#)
        } else {
            StubResponse::new(401).with_body(r#"{"error":"unauthorized"}"#)
        }
    });

    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_string_lossy().into_owned();

    let (mut client, server_handle) = start_server().await;

    // 1. Environment CRUD + secret masking.
    let (is_err, created_env) = client
        .call_tool(
            "create_environment",
            json!({
                "workspace_root": root,
                "name": "dev",
                "base": [{ "key": "baseUrl", "value": server.url() }],
                "local": [{ "key": "apiKey", "value": "secret-42" }],
            }),
        )
        .await;
    assert!(!is_err, "create_environment failed: {created_env}");

    let (is_err, masked) = client
        .call_tool(
            "get_environment",
            json!({ "workspace_root": root, "name": "dev" }),
        )
        .await;
    assert!(!is_err);
    assert_eq!(masked["secrets_masked"], json!(true));
    assert_eq!(masked["local"][0]["value"], json!("***"));

    let (is_err, unmasked) = client
        .call_tool(
            "get_environment",
            json!({ "workspace_root": root, "name": "dev", "include_secrets": true }),
        )
        .await;
    assert!(!is_err);
    assert_eq!(unmasked["local"][0]["value"], json!("secret-42"));

    // 2. Collection + Request CRUD.
    let (is_err, col) = client
        .call_tool(
            "create_collection",
            json!({
                "workspace_root": root,
                "name": "api",
                "config": "X-API-Key: {{apiKey}}\n",
            }),
        )
        .await;
    assert!(!is_err, "create_collection failed: {col}");

    let (is_err, req) = client
        .call_tool(
            "create_request",
            json!({
                "workspace_root": root,
                "parent_id": "api",
                "name": "hello",
                "content": "GET {{baseUrl}}/hello\n\n::: post\nconsole.log(\"ran via mcp\");\ntest(\"ok\", () => expect(res.status).toBe(200));\n",
            }),
        )
        .await;
    assert!(!is_err, "create_request failed: {req}");
    assert_eq!(req["id"], json!("api/hello.postino"));

    // 3. Execute request against loopback TestServer.
    let (is_err, exec) = client
        .call_tool(
            "execute_request",
            json!({
                "workspace_root": root,
                "request_id": "api/hello.postino",
                "env": "dev",
                "runtime": "quickjs",
            }),
        )
        .await;
    assert!(!is_err, "execute_request failed: {exec}");
    assert_eq!(exec["response"]["status"], json!(200));
    assert_eq!(exec["response"]["body"], json!(r#"{"hello":"mcp"}"#));
    assert_eq!(exec["tests"][0]["passed"], json!(true));
    assert_eq!(exec["console"][0]["text"], json!("ran via mcp"));

    // 4. Destructive delete requires confirm: true.
    let (is_err, guard) = client
        .call_tool(
            "delete_request",
            json!({
                "workspace_root": root,
                "request_id": "api/hello.postino",
            }),
        )
        .await;
    assert!(is_err);
    assert_eq!(guard["kind"], json!("confirmation_required"));
    assert!(dir.path().join("api/hello.postino").is_file());

    let (is_err, deleted) = client
        .call_tool(
            "delete_collection",
            json!({
                "workspace_root": root,
                "folder_id": "api",
                "confirm": true,
            }),
        )
        .await;
    assert!(!is_err, "delete_collection failed: {deleted}");
    assert!(!dir.path().join("api").exists());

    // 5. Path traversal rejected cleanly.
    let (is_err, traversal) = client
        .call_tool(
            "get_request",
            json!({
                "workspace_root": root,
                "request_id": "../escape.postino",
            }),
        )
        .await;
    assert!(is_err);
    assert_eq!(traversal["kind"], json!("path_outside_workspace"));

    // Sanity-check filesystem stayed clean.
    assert!(fs::read_dir(dir.path()).is_ok());

    drop(client);
    server_handle.await.expect("server shutdown");
    drop(server);
    http_handle.join().expect("http server");
}
