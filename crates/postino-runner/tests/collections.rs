//! End-to-end tests for collection settings inheritance and script chaining in `postino-runner`.
#![allow(clippy::expect_used)]

use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

use postino_core::{Auth, CollectionSettings, Environment, KeyValue, Method, Request};
use postino_http::SendOptions;
use postino_http::test_support::{CapturedRequest, StubResponse, TestServer};
use postino_runner::{
    FailedStage, Runner, SessionEnv, preview_with_collections, used_variables_with_collections,
};
use postino_script::QuickJsEngine;
use pretty_assertions::assert_eq;

fn start_server<F>(respond_with: F) -> (TestServer, mpsc::Receiver<CapturedRequest>, JoinHandle<()>)
where
    F: Fn(&CapturedRequest) -> StubResponse + Send + 'static,
{
    let server = TestServer::start();
    let (tx, rx) = mpsc::channel();
    let handle = server.serve(move |captured| {
        let response = respond_with(&captured);
        let _ = tx.send(captured);
        response
    });
    (server, rx, handle)
}

fn runner() -> Runner {
    Runner::new(Arc::new(QuickJsEngine::new()), SendOptions::default())
}

fn header_value<'a>(captured: &'a CapturedRequest, name: &str) -> Option<&'a str> {
    captured
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
fn nested_collection_headers_merge_and_override_case_insensitively() {
    let (server, rx, handle) = start_server(|_| StubResponse::new(200).with_body("ok"));

    let mut disabled = KeyValue::new("X-Shared", "disabled-inner");
    disabled.enabled = false;
    let outer = CollectionSettings {
        headers: vec![
            KeyValue::new("X-Outer", "from-outer"),
            KeyValue::new("X-Shared", "from-outer"),
            KeyValue::new("X-Override", "from-outer"),
        ],
        ..CollectionSettings::default()
    };
    let inner = CollectionSettings {
        headers: vec![
            KeyValue::new("x-override", "from-inner"),
            disabled,
            KeyValue::new("X-Inner", "from-inner"),
        ],
        ..CollectionSettings::default()
    };
    let request = Request {
        method: Method::Get,
        url: format!("{}/headers", server.url()),
        headers: vec![KeyValue::new("X-INNER", "from-request")],
        pre_script: r#"
            const outer = req.headers.get("X-Outer");
            req.headers.set("X-Seen-Outer", outer);
        "#
        .to_string(),
        ..Request::default()
    };

    let mut session = SessionEnv::new();
    let result = runner().run_with_collections(
        &request,
        &[outer, inner],
        &Environment::default(),
        &mut session,
    );
    assert!(result.failed_stage.is_none());

    let captured = rx.recv().expect("captured");
    assert_eq!(header_value(&captured, "X-Outer"), Some("from-outer"));
    assert_eq!(header_value(&captured, "X-Shared"), Some("from-outer"));
    assert_eq!(header_value(&captured, "X-Override"), Some("from-inner"));
    assert_eq!(header_value(&captured, "X-Inner"), Some("from-request"));
    assert_eq!(header_value(&captured, "X-Seen-Outer"), Some("from-outer"));

    drop(server);
    handle.join().expect("server thread");
}

#[test]
fn variable_precedence_follows_request_session_inner_outer_env() {
    let (server, rx, handle) = start_server(|_| StubResponse::new(200).with_body("ok"));

    let env = Environment {
        name: "dev".to_string(),
        variables: vec![
            KeyValue::new("v_req", "env"),
            KeyValue::new("v_ses", "env"),
            KeyValue::new("v_in", "env"),
            KeyValue::new("v_out", "env"),
            KeyValue::new("v_env", "env"),
        ],
    };
    let outer = CollectionSettings {
        vars: vec![
            KeyValue::new("v_req", "outer"),
            KeyValue::new("v_ses", "outer"),
            KeyValue::new("v_in", "outer"),
            KeyValue::new("v_out", "outer"),
        ],
        ..CollectionSettings::default()
    };
    let inner = CollectionSettings {
        vars: vec![
            KeyValue::new("v_req", "inner"),
            KeyValue::new("v_ses", "inner"),
            KeyValue::new("v_in", "inner"),
        ],
        ..CollectionSettings::default()
    };
    let mut session = SessionEnv::new();
    session.set("v_req", "session");
    session.set("v_ses", "session");

    let request = Request {
        method: Method::Get,
        url: format!(
            "{}/vars?a={{{{v_req}}}}&b={{{{v_ses}}}}&c={{{{v_in}}}}&d={{{{v_out}}}}&e={{{{v_env}}}}",
            server.url()
        ),
        pre_script: r#"
            vars.set("v_req", "request");
            req.headers.set("X-Script-In", env.get("v_in"));
            req.headers.set("X-Script-Out", env.get("v_out"));
            env.set("v_in", "session-after-set");
        "#
        .to_string(),
        ..Request::default()
    };

    let result = runner().run_with_collections(&request, &[outer, inner], &env, &mut session);
    assert!(result.failed_stage.is_none());

    let captured = rx.recv().expect("captured");
    assert_eq!(
        captured.url,
        "/vars?a=request&b=session&c=session-after-set&d=outer&e=env"
    );
    assert_eq!(header_value(&captured, "X-Script-In"), Some("inner"));
    assert_eq!(header_value(&captured, "X-Script-Out"), Some("outer"));
    // `env.set` writes only to session_env.
    assert!(
        session
            .as_slice()
            .iter()
            .any(|kv| kv.key == "v_in" && kv.value == "session-after-set")
    );

    drop(server);
    handle.join().expect("server thread");
}

#[test]
fn auth_inheritance_resolves_bottom_up_and_preserves_explicit_none() {
    let outer = CollectionSettings {
        auth: Auth::Bearer {
            token: "{{outerToken}}".to_string(),
        },
        vars: vec![KeyValue::new("outerToken", "tok-outer")],
        ..CollectionSettings::default()
    };
    let inner_inherit = CollectionSettings::default();
    let inner_none = CollectionSettings {
        auth: Auth::None,
        ..CollectionSettings::default()
    };
    let inner_basic = CollectionSettings {
        auth: Auth::Basic {
            username: "ada".to_string(),
            password: "secret".to_string(),
        },
        ..CollectionSettings::default()
    };

    let inherit_req = Request {
        method: Method::Get,
        url: "https://example.com".to_string(),
        auth: Auth::Inherit,
        ..Request::default()
    };
    let none_req = Request {
        method: Method::Get,
        url: "https://example.com".to_string(),
        auth: Auth::None,
        ..Request::default()
    };

    // Request inherits through inner_inherit to outer bearer.
    let p = preview_with_collections(
        &inherit_req,
        &[outer.clone(), inner_inherit.clone()],
        &Environment::default(),
        &SessionEnv::new(),
    );
    assert_eq!(p.resolved.headers[0].value, "Bearer tok-outer".to_string());
    let used = used_variables_with_collections(&inherit_req, &[outer.clone(), inner_inherit]);
    assert!(used.iter().any(|u| u.name == "outerToken"));

    // Inner collection explicit Auth::None blocks outer bearer.
    let p_none = preview_with_collections(
        &inherit_req,
        &[outer.clone(), inner_none],
        &Environment::default(),
        &SessionEnv::new(),
    );
    assert!(p_none.resolved.headers.is_empty());

    // Inner collection Auth::Basic overrides outer bearer.
    let p_basic = preview_with_collections(
        &inherit_req,
        &[outer.clone(), inner_basic],
        &Environment::default(),
        &SessionEnv::new(),
    );
    assert!(p_basic.resolved.headers[0].value.starts_with("Basic "));

    // Existing request with Auth::None never inherits parent auth.
    let p_req_none = preview_with_collections(
        &none_req,
        &[outer],
        &Environment::default(),
        &SessionEnv::new(),
    );
    assert!(p_req_none.resolved.headers.is_empty());
}

#[test]
fn chained_pre_scripts_run_outer_to_request_and_abort_on_error() {
    let (server, rx, handle) = start_server(|_| StubResponse::new(200).with_body("ok"));

    let outer = CollectionSettings {
        pre_script: r#"
            vars.set("trace", "outer");
            env.set("step", "1");
            req.headers.set("X-Chain", "outer");
            console.log("pre-outer");
        "#
        .to_string(),
        ..CollectionSettings::default()
    };
    let inner = CollectionSettings {
        pre_script: r#"
            vars.set("trace", vars.get("trace") + "-inner");
            env.set("step", env.get("step") + "2");
            req.headers.set("X-Chain", req.headers.get("X-Chain") + ">inner");
            console.log("pre-inner");
        "#
        .to_string(),
        ..CollectionSettings::default()
    };
    let request = Request {
        method: Method::Get,
        url: format!("{}/chain?t={{{{trace}}}}&s={{{{step}}}}", server.url()),
        pre_script: r#"
            vars.set("trace", vars.get("trace") + "-req");
            req.headers.set("X-Chain", req.headers.get("X-Chain") + ">req");
            console.log("pre-req");
        "#
        .to_string(),
        ..Request::default()
    };

    let mut session = SessionEnv::new();
    let result = runner().run_with_collections(
        &request,
        &[outer.clone(), inner],
        &Environment::default(),
        &mut session,
    );
    assert!(result.failed_stage.is_none(), "{:?}", result.failed_stage);
    let captured = rx.recv().expect("captured");
    assert_eq!(captured.url, "/chain?t=outer-inner-req&s=12");
    assert_eq!(header_value(&captured, "X-Chain"), Some("outer>inner>req"));
    let logs: Vec<&str> = result.console.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(logs, vec!["pre-outer", "pre-inner", "pre-req"]);

    // An error in the inner pre-script aborts sending and preserves outer console lines.
    let failing_inner = CollectionSettings {
        pre_script: "throw new Error('stop here');".to_string(),
        ..CollectionSettings::default()
    };
    let aborted = runner().run_with_collections(
        &request,
        &[outer, failing_inner],
        &Environment::default(),
        &mut session,
    );
    assert!(matches!(aborted.failed_stage, Some(FailedStage::Pre(_))));
    assert!(aborted.response.is_none());
    assert!(rx.try_recv().is_err(), "request must not be sent");
    let logs: Vec<&str> = aborted.console.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(logs, vec!["pre-outer"]);

    drop(server);
    handle.join().expect("server thread");
}

#[test]
fn chained_post_scripts_thread_mutated_response_and_stop_on_error() {
    // Server returns base64-encoded JSON; outer collection post-script decodes it via res.setBody.
    let encoded = postino_core::functions::base64_encode(r#"{"secret":42}"#);
    let (server, _rx, handle) =
        start_server(move |_| StubResponse::new(200).with_body(encoded.clone()));

    let outer = CollectionSettings {
        post_script: r#"
            const decoded = util.base64Decode(res.body);
            res.setBody(decoded);
            vars.set("decodedBy", "outer");
            console.log("post-outer");
        "#
        .to_string(),
        ..CollectionSettings::default()
    };
    let request = Request {
        method: Method::Get,
        url: format!("{}/encrypted", server.url()),
        post_script: r#"
            console.log("post-req");
            test("decrypted json is visible to child", () => {
                expect(res.json().secret).toBe(42);
                expect(vars.get("decodedBy")).toBe("outer");
            });
        "#
        .to_string(),
        ..Request::default()
    };

    let mut session = SessionEnv::new();
    let result =
        runner().run_with_collections(&request, &[outer], &Environment::default(), &mut session);
    assert!(result.failed_stage.is_none());
    assert_eq!(result.tests.len(), 1);
    assert!(result.tests[0].passed, "{:?}", result.tests[0].message);
    assert_eq!(
        result.response.as_ref().expect("response").body,
        br#"{"secret":42}"#
    );
    let logs: Vec<&str> = result.console.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(logs, vec!["post-outer", "post-req"]);

    // An uncaught error in outer post-script stops remaining post-scripts, keeping response + logs.
    let failing_outer = CollectionSettings {
        post_script: r#"
            console.log("before-throw");
            throw new Error("post boom");
        "#
        .to_string(),
        ..CollectionSettings::default()
    };
    let failed = runner().run_with_collections(
        &request,
        &[failing_outer],
        &Environment::default(),
        &mut session,
    );
    assert!(matches!(failed.failed_stage, Some(FailedStage::Post(_))));
    assert!(failed.response.is_some());
    assert!(failed.tests.is_empty(), "request post-script must not run");
    let logs: Vec<&str> = failed.console.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(logs, vec!["before-throw"]);

    drop(server);
    handle.join().expect("server thread");
}
