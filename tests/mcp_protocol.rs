#[path = "../src/config.rs"]
pub mod config;
#[path = "../src/error.rs"]
pub mod error;
#[path = "../src/gateway/mod.rs"]
pub mod gateway;
#[path = "../src/key.rs"]
pub mod key;
#[path = "../src/protocol.rs"]
pub mod protocol;
#[path = "../src/worker/mod.rs"]
pub mod worker;

use actix_web::{
    dev::ServiceResponse,
    http::{Method, StatusCode},
    test::{self, TestRequest},
};
use config::{ForbiddenTargets, JobLimits, ServeConfig, WorkerConfig};
use gateway::{AppFactory, worker::WorkerClient};
use gateway::{build_app, tools::GemcpService};
use key::KeyStore;
use rmcp::ServerHandler;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::net::UnixStream;

const MAX_BODY: usize = 1024;

fn gateway_config(dir: &Path, limit: u32) -> ServeConfig {
    ServeConfig {
        domain: "localhost".parse().unwrap(),
        bind: [127, 0, 0, 1].into(),
        port: 8765,
        workers: None,
        key_dir: dir.into(),
        rate_limit_per_minute: limit,
        worker_socket: None,
        worker_timeout_secs: 30,
        max_body_bytes: MAX_BODY,
        max_output_bytes: 32768,
    }
}

fn worker_config(dir: &Path) -> WorkerConfig {
    WorkerConfig {
        worker_socket: dir.join("w"),
        workspace_dir: dir.into(),
        cache_dir: dir.join("cache"),
        max_output_bytes: 32768,
        jobs: JobLimits {
            max_jobs: 2,
            wait_secs: 1,
            timeout_secs: 10,
        },
        forbidden_targets: ForbiddenTargets::try_new(vec![([127, 0, 0, 1], 1).into()]).unwrap(),
        isolation_check_secs: 30,
    }
}

async fn setup(
    limit: u32,
) -> (
    TempDir,
    String,
    impl AsyncFn(TestRequest) -> ServiceResponse,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = gateway_config(dir.path(), limit);
    let keys = KeyStore::ensure(dir.path()).unwrap();
    let path = format!("/mcp/{}", KeyStore::show(dir.path()).unwrap());
    let app = test::init_service(build_app(&cfg, Arc::new(keys))).await;
    (dir, path, async move |req: TestRequest| {
        test::call_service(&app, req.to_request()).await
    })
}

fn request(method: Method, path: &str) -> TestRequest {
    TestRequest::default()
        .method(method)
        .uri(path)
        .insert_header(("host", "localhost"))
        .insert_header(("accept", "application/json, text/event-stream"))
}

fn post_json(path: &str, body: Value) -> TestRequest {
    request(Method::POST, path).set_json(body)
}

fn list(path: &str) -> TestRequest {
    post_json(
        path,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    )
}

fn call(path: &str, name: &str, args: Value) -> TestRequest {
    post_json(
        path,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":name,"arguments":args}}),
    )
}

fn ping(path: &str) -> TestRequest {
    call(path, "ping", json!({}))
}

async fn rpc(response: ServiceResponse, id: u32) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    assert!(!response.headers().contains_key("mcp-session-id"));
    let body: Value = test::read_body_json(response).await;
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], id);
    body
}

async fn assert_pong(response: ServiceResponse) {
    let body = rpc(response, 3).await;
    assert!(body.get("error").is_none());
    assert_eq!(
        body["result"]["content"],
        json!([{"type":"text","text":"pong"}])
    );
    assert_ne!(body["result"]["isError"], true);
}

#[actix_web::test]
#[serial_test::parallel]
async fn unauthenticated_clients_cannot_list_tools() {
    let (_dir, _path, send) = setup(120).await;
    let other = tempfile::tempdir().unwrap();
    let wrong = KeyStore::rotate(other.path()).unwrap();
    for path in [
        "/mcp",
        "/mcp/",
        &format!("/mcp/{wrong}"),
        &format!("/mcp/{}", &wrong[..42]),
        &format!("/mcp/{}!", &wrong[..42]),
        &format!("/mcp/{wrong}a"),
    ] {
        let response = send(list(path)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "application/json"
        );
        assert_eq!(
            test::read_body(response).await,
            r#"{"error":"unauthorized"}"#
        );
    }
}

#[actix_web::test]
#[serial_test::parallel]
async fn initialize_negotiates_supported_handshakes() {
    let (_dir, path, send) = setup(120).await;
    for (requested, expected) in [
        ("2025-11-25", "2025-11-25"),
        ("2024-11-05", "2024-11-05"),
        ("2099-01-01", "2025-11-25"),
    ] {
        let init = post_json(
            &path,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":requested,"clientInfo":{"name":"gemcp-check","version":"0.1"},"capabilities":{}}}),
        );
        let body = rpc(send(init).await, 1).await;
        let result = &body["result"];
        assert_eq!(result["serverInfo"]["name"], "gemcp");
        assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(result["capabilities"]["tools"].is_object());
        let version = result["protocolVersion"].as_str().unwrap();
        assert!(
            GemcpService::new(None, 32768)
                .supported_protocol_versions()
                .iter()
                .any(|v| v.as_str() == version)
        );
        assert_eq!(version, expected);
        let notification = post_json(
            &path,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .insert_header(("mcp-protocol-version", version));
        let response = send(notification).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(test::read_body(response).await.is_empty());
        let listed = rpc(
            send(list(&path).insert_header(("mcp-protocol-version", version))).await,
            2,
        )
        .await;
        assert_eq!(listed["result"]["tools"][0]["name"], "ping");
        assert_pong(send(ping(&path).insert_header(("mcp-protocol-version", version))).await).await;
    }
}

#[actix_web::test]
#[serial_test::parallel]
async fn tool_schemas_annotations_and_local_behavior() {
    let (_dir, path, send) = setup(120).await;
    let body = rpc(send(list(&path)).await, 2).await;
    let result = &body["result"];
    assert!(result.get("nextCursor").is_none());
    let tools = result["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 11);
    for (tool, (name, properties, required)) in tools.iter().zip([
        ("ping", "", ""),
        ("workspace_snapshot", "path", ""),
        ("list_files", "glob limit path", ""),
        ("search_code", "context_lines path query regex", "query"),
        ("read_files", "files", "files"),
        ("write_file", "content mode path", "path content mode"),
        ("edit_file", "edits expected_hash path", "path edits"),
        (
            "exec_command",
            "background command cwd timeout_secs",
            "command",
        ),
        ("job_status", "cursor job_id", "job_id"),
        ("job_cancel", "job_id", "job_id"),
        ("web_fetch", "url", "url"),
    ]) {
        assert_eq!(tool["name"], name);
        let read_only = !matches!(
            name,
            "write_file" | "edit_file" | "exec_command" | "job_cancel"
        );
        assert_eq!(
            tool["annotations"],
            json!({"readOnlyHint":read_only,"destructiveHint":!read_only,"openWorldHint":matches!(name,"exec_command" | "web_fetch")})
        );
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let mut keys: Vec<_> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys.join(" "), properties);
        let required: Vec<_> = required.split_whitespace().collect();
        assert_eq!(
            schema.get("required").cloned().unwrap_or(json!([])),
            json!(required)
        );
    }
    assert_eq!(
        tools[2]["inputSchema"]["properties"]["limit"]["maximum"],
        1000
    );
    assert_eq!(
        tools[3]["inputSchema"]["properties"]["context_lines"]["maximum"],
        5
    );
    assert_eq!(
        tools[5]["inputSchema"]["properties"]["mode"]["enum"],
        json!(["create", "overwrite", "append"])
    );
    for (i, name, max, required) in [
        (4, "files", 10, json!(["path"])),
        (6, "edits", 50, json!(["old_text", "new_text"])),
    ] {
        let array = &tools[i]["inputSchema"]["properties"][name];
        assert_eq!(array["type"], "array");
        assert_eq!(array["minItems"], 1);
        assert_eq!(array["maxItems"], max);
        assert_eq!(array["items"]["additionalProperties"], false);
        assert_eq!(array["items"]["required"], required);
    }
    let nonempty = json!({"type":"string","minLength":1});
    assert_eq!(
        tools[7]["inputSchema"]["properties"],
        json!({
            "command":nonempty, "cwd":nonempty, "background":{"type":"boolean","default":false},
            "timeout_secs":{"type":"integer","minimum":1,"maximum":1800}
        })
    );
    assert_eq!(
        tools[8]["inputSchema"]["properties"],
        json!({
            "job_id":nonempty, "cursor":{"oneOf":[{"type":"string","pattern":"^[0-9]+$"},{"type":"integer","minimum":0}]}
        })
    );
    assert_eq!(
        tools[9]["inputSchema"]["properties"],
        json!({"job_id":nonempty})
    );
    assert_eq!(
        tools[10]["inputSchema"]["properties"],
        json!({"url":{"type":"string","minLength":1,"format":"uri"}})
    );
    let tool = &tools[0];
    assert_eq!(tool["name"], "ping");
    assert!(tool["description"].as_str().unwrap().contains("pong"));
    assert_eq!(
        tool["inputSchema"],
        json!({"type":"object","properties":{},"additionalProperties":false})
    );
    assert_eq!(
        tool["annotations"],
        json!({"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false})
    );
    assert_pong(send(ping(&path)).await).await;
    assert_pong(send(call(&path, "ping", json!({"x":1}))).await).await;
    for (name, args) in [
        ("list_files", json!({})),
        ("web_fetch", json!({"url":"https://example.test/"})),
    ] {
        let body = rpc(send(call(&path, name, args)).await, 3).await;
        assert_eq!(body["result"]["isError"], true);
        assert_eq!(
            body["result"]["content"][0]["text"],
            "sandbox unavailable: worker not configured"
        );
    }
}

#[actix_web::test]
#[serial_test::parallel]
async fn workspace_tools_round_trip_over_mcp_and_unix_frames() {
    let auth = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut cfg = gateway_config(auth.path(), 120);
    cfg.max_output_bytes = 1024;
    let keys = Arc::new(KeyStore::ensure(auth.path()).unwrap());
    let endpoint = format!("/mcp/{}", KeyStore::show(auth.path()).unwrap());
    let state = worker::WorkerState::new(&worker_config(workspace.path()));
    let mut client = WorkerClient::new("unused".into(), Duration::from_secs(5));
    client.connector = Some(Box::new(move || {
        let (client, stream) = UnixStream::pair()?;
        let state = state.clone();
        tokio::spawn(async move { worker::handle(stream, state).await.unwrap() });
        Ok(client)
    }));
    let factory = AppFactory::with_worker(&cfg, keys, Some(Arc::new(client)));
    let app = test::init_service(factory.build()).await;
    let invoke = async |name: &str, args: Value| {
        let req = call(&endpoint, name, args).to_request();
        let body = rpc(test::call_service(&app, req).await, 3).await;
        assert!(body.get("error").is_none(), "{body}");
        body["result"].clone()
    };
    let blocked = invoke("web_fetch", json!({"url":"https://203.0.113.1/private"})).await;
    assert_eq!(blocked["isError"], true);
    assert_eq!(
        blocked["content"][0]["text"],
        "error (blocked_target): target address is not public"
    );
    let write = invoke(
        "write_file",
        json!({"path":"a","mode":"create","content":"one\ntwo\n"}),
    )
    .await;
    assert_ne!(write["isError"], true);
    let read = invoke("read_files", json!({"files":[{"path":"a"}]})).await;
    let hash = &read["structuredContent"]["files"][0]["hash"];
    assert!(hash.as_str().unwrap().starts_with("sha256:"));
    assert_eq!(hash, &write["structuredContent"]["hash"]);
    let edit = invoke(
        "edit_file",
        json!({"path":"a","expected_hash":hash,"edits":[{"old_text":"one","new_text":"first"}]}),
    )
    .await;
    assert!(
        edit["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("+first")
    );
    assert_eq!(
        invoke("list_files", json!({})).await["structuredContent"]["entries"],
        json!(["a"])
    );
    let search = invoke("search_code", json!({"query":"first"})).await;
    assert_eq!(
        search["structuredContent"]["matches"][0],
        json!({"path":"a","line":1,"text":"first"})
    );
    std::fs::write(workspace.path().join("a"), "界".repeat(2000)).unwrap();
    let read = invoke(
        "read_files",
        json!({"files":[{"path":"a"}],"max_output_bytes":1048576}),
    )
    .await;
    assert_eq!(read["structuredContent"]["truncated"], true);
    let text = read["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= 1024 && text.contains("[truncated]"));
    let exec = invoke(
        "exec_command",
        json!({"command":"cat a; exec sleep 10", "background":true}),
    )
    .await;
    let job = &exec["structuredContent"];
    assert_eq!(job["status"], "running");
    let id = &job["job_id"];
    let status = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let result = invoke(
                "job_status",
                json!({"job_id":id, "cursor":"0", "max_output_bytes":1048576}),
            )
            .await;
            assert_ne!(result["isError"], true);
            if !result["structuredContent"]["output"]
                .as_str()
                .unwrap()
                .is_empty()
            {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let data = &status["structuredContent"];
    let output = data["output"].as_str().unwrap();
    let text = status["content"][0]["text"].as_str().unwrap();
    assert_eq!(data["status"], "running");
    assert_eq!(data["next_cursor"], output.len().to_string());
    assert!(output.chars().all(|ch| ch == '界'));
    assert!(text.len() <= 1024 && text.ends_with(output));
    let cancel = invoke("job_cancel", json!({"job_id":id})).await;
    assert_eq!(cancel["structuredContent"]["status"], "cancelled");
    assert!(cancel["content"][0]["text"].as_str().unwrap().len() <= 1024);
    let unknown = invoke("job_status", json!({"job_id":"missing"})).await;
    assert_eq!(unknown["isError"], true);
    assert!(
        unknown["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown_job")
    );
    let bad = invoke("list_files", json!({"limit":0})).await;
    assert_eq!(bad["isError"], true);
    assert!(
        bad["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("error (invalid_arguments): ")
    );
}

#[actix_web::test]
#[serial_test::parallel]
async fn gateway_bounds_untrusted_worker_responses() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = gateway_config(dir.path(), 120);
    cfg.max_output_bytes = 1024;
    let keys = Arc::new(KeyStore::ensure(dir.path()).unwrap());
    let path = format!("/mcp/{}", KeyStore::show(dir.path()).unwrap());
    let mut client = WorkerClient::new("unused".into(), Duration::from_secs(3));
    client.connector = Some(Box::new(|| {
        let (client, mut stream) = UnixStream::pair()?;
        tokio::spawn(async move {
            let frame = protocol::read_frame(&mut stream, 1024).await.unwrap();
            let req = protocol::decode_request(&frame).unwrap();
            assert_eq!(req.args["max_output_bytes"], 1024);
            let result = match req.op.as_str() {
                "list_files" => {
                    json!({"ok":true,"text":"界".repeat(1000),"structured":{"test":true}})
                }
                "workspace_snapshot" => json!({"ok":true,"text":"plain"}),
                "write_file" => json!({"ok":true,"text":"secret","structured":[]}),
                "edit_file" => json!({"ok":true,"text":"secret","structured":"secret"}),
                "job_cancel" => json!({"ok":true,"text":"secret","structured":null}),
                // Each newline becomes two bytes on the wire. The object adds eight.
                "exec_command" => {
                    json!({"ok":true,"text":"ok","structured":{"x":"\n".repeat(8188)}})
                }
                "job_status" => {
                    json!({"ok":true,"text":"secret","structured":{"x":"\n".repeat(8189)}})
                }
                "read_files" | "web_fetch" => {
                    json!({"ok":false,"error":{"code":"Invalid\nCode","message":format!("a\u{1}b\n\t{}","x".repeat(600))}})
                }
                _ => json!({"text":123}),
            };
            let reply = protocol::Response::success(req.id, result);
            protocol::write_frame(&mut stream, &serde_json::to_vec(&reply).unwrap())
                .await
                .unwrap();
        });
        Ok(client)
    }));
    let factory = AppFactory::with_worker(&cfg, keys, Some(Arc::new(client)));
    let app = test::init_service(factory.build()).await;
    let send = async |name: &str| {
        test::call_service(
            &app,
            call(&path, name, json!({"max_output_bytes":999999})).to_request(),
        )
        .await
    };
    let good = rpc(send("list_files").await, 3).await;
    let text = good["result"]["content"][0]["text"].as_str().unwrap();
    let (prefix, suffix) = text.split_once("\n[truncated: ").unwrap();
    assert!(text.len() <= 1024 && prefix.chars().all(|c| c == '界'));
    assert_eq!(suffix, format!("{} bytes omitted]", 3000 - prefix.len()));
    assert_eq!(good["result"]["structuredContent"]["test"], true);
    let plain = rpc(send("workspace_snapshot").await, 3).await;
    assert_eq!(plain["result"]["content"][0]["text"], "plain");
    assert!(plain["result"].get("structuredContent").is_none());
    let exact = rpc(send("exec_command").await, 3).await;
    assert_eq!(exact["result"]["structuredContent"]["x"], "\n".repeat(8188));
    for name in ["read_files", "web_fetch"] {
        let failure = rpc(send(name).await, 3).await;
        assert_eq!(failure["result"]["isError"], true);
        assert_eq!(
            failure["result"]["content"][0]["text"],
            format!("error (error): ab\n\t{}", "x".repeat(495))
        );
    }
    for name in [
        "search_code",
        "write_file",
        "edit_file",
        "job_cancel",
        "job_status",
    ] {
        assert_unavailable(send(name).await, "protocol").await;
    }
}

#[actix_web::test]
#[serial_test::parallel]
async fn routes_are_exact_and_never_redirect() {
    let (_dir, path, send) = setup(120).await;
    for url in [
        &format!("{path}/"),
        &format!("{path}/extra"),
        "/other",
        "/healthz",
        "/%6dcp/wrong",
    ] {
        let response = send(ping(url)).await;
        assert!(!response.status().is_redirection());
        assert!(!response.headers().contains_key("location"));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(test::read_body(response).await, r#"{"error":"not_found"}"#);
    }
    for method in [Method::GET, Method::DELETE] {
        assert_eq!(
            send(request(method, &path)).await.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
    let response = send(request(Method::GET, "/healthz")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(test::read_body(response).await, "ok");
}

#[actix_web::test]
#[serial_test::parallel]
async fn bad_requests_do_not_break_subsequent_calls() {
    let (_dir, path, send) = setup(120).await;
    let data = |bytes: Vec<u8>| {
        request(Method::POST, &path)
            .insert_header(("content-type", "application/json"))
            .set_payload(bytes)
    };
    for (req, expected) in [
        (data(b"{".to_vec()), StatusCode::BAD_REQUEST),
        (
            post_json(&path, json!({"jsonrpc":"2.0","id":7})),
            StatusCode::BAD_REQUEST,
        ),
        (
            data(vec![b'x'; MAX_BODY + 1]),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            ping(&path).insert_header(("content-type", "text/plain")),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            ping(&path).insert_header(("host", "untrusted.example")),
            StatusCode::FORBIDDEN,
        ),
        (
            ping(&path).insert_header(("accept", "application/json")),
            StatusCode::NOT_ACCEPTABLE,
        ),
    ] {
        assert_eq!(send(req).await.status(), expected);
        assert_pong(send(ping(&path)).await).await;
    }
    let body = rpc(send(call(&path, "nope", json!({}))).await, 3).await;
    assert_eq!(body["error"]["code"], -32602);
    assert!(body.get("result").is_none());
    assert_pong(send(ping(&path)).await).await;
}

#[actix_web::test]
#[serial_test::parallel]
async fn rotation_revokes_old_endpoint_on_next_request() {
    let (dir, path, send) = setup(120).await;
    assert_pong(send(ping(&path)).await).await;
    let new = KeyStore::rotate(dir.path()).unwrap();
    assert_eq!(send(ping(&path)).await.status(), StatusCode::UNAUTHORIZED);
    assert_pong(send(ping(&format!("/mcp/{new}"))).await).await;
}

#[actix_web::test]
#[serial_test::parallel]
async fn rate_limit_runs_before_auth_and_includes_health() {
    let (_dir, path, send) = setup(3).await;
    let client = |req: TestRequest| req.insert_header(("x-forwarded-for", "192.0.2.1, 127.0.0.1"));
    for _ in 0..3 {
        assert_eq!(
            send(client(list("/mcp/bad"))).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for req in [
        client(list("/mcp")),
        client(ping(&path)),
        client(request(Method::GET, "/healthz")),
    ] {
        let response = send(req).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: u64 = response
            .headers()
            .get("retry-after")
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&retry));
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            test::read_body(response).await,
            r#"{"error":"rate_limited"}"#
        );
    }
    assert_pong(send(ping(&path).insert_header(("x-forwarded-for", "192.0.2.2, 127.0.0.1"))).await)
        .await;
}

#[actix_web::test]
// Tracing caches callsite interest globally, so install the subscriber in isolation.
#[serial_test::serial]
async fn trace_logging_excludes_credentials_headers_and_rpc_payloads() {
    use std::io::{Read, Seek};
    let mut logs = tempfile::tempfile().unwrap();
    let subscriber = gateway::log_subscriber("trace", logs.try_clone().unwrap()).unwrap();
    let _guard = tracing::subscriber::set_default(subscriber);
    let (_dir, path, send) = setup(120).await;
    let key = &path[5..];
    let bad = "X".repeat(43);
    assert_eq!(send(list(&format!("/mcp/{bad}"))).await.status(), 401);
    let req = call(
        &format!("{path}?q=query-secret"),
        "ping",
        json!({"private":"argument-secret"}),
    )
    .insert_header(("authorization", "Bearer token-secret"));
    assert_pong(send(req).await).await;
    assert_eq!(
        send(ping(&path).insert_header(("host", "header-secret")))
            .await
            .status(),
        403
    );
    let _ = send(call(&path, key, json!({}))).await;
    let _ = send(call(
        &path,
        "web_fetch",
        json!({"url":"https://example.test/web-secret"}),
    ))
    .await;
    logs.rewind().unwrap();
    let mut text = String::new();
    logs.read_to_string(&mut text).unwrap();
    assert!(text.contains("tool_called name=ping"));
    assert!(text.contains("tool_called name=web_fetch"));
    assert!(text.contains("key rejected"));
    for forbidden in [
        key,
        &bad,
        "/mcp/",
        "query-secret",
        "argument-secret",
        "token-secret",
        "header-secret",
        "web-secret",
        "pong",
    ] {
        assert!(!text.contains(forbidden));
    }
}

#[actix_web::test]
#[serial_test::parallel]
async fn unparseable_forwarded_address_falls_back_to_the_peer_ip() {
    let (_dir, path, send) = setup(1).await;
    let req = |port| {
        ping(&path)
            .peer_addr(([192, 0, 2, 10], port).into())
            .insert_header(("x-forwarded-for", "invalid, 192.0.2.9"))
    };
    assert_pong(send(req(1000)).await).await;
    assert_eq!(send(req(2000)).await.status(), 429);
    assert_pong(send(ping(&path).peer_addr(([192, 0, 2, 9], 1000).into())).await).await;
}

async fn assert_unavailable(response: ServiceResponse, code: &str) {
    let body = rpc(response, 3).await;
    assert_eq!(body["result"]["isError"], true);
    assert!(body["result"].get("structuredContent").is_none());
    let text = body["result"]["content"][0]["text"].as_str().unwrap();
    if code == "unavailable" {
        assert!(text.starts_with("sandbox unavailable: "), "{text}");
    } else {
        assert!(
            text.starts_with(&format!("sandbox error ({code}): ")),
            "{text}"
        );
    }
    assert!(!text.contains("pong"));
    assert!(!text.contains("secret"));
}

#[actix_web::test]
#[serial_test::parallel]
async fn missing_worker_is_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = gateway_config(dir.path(), 120);
    cfg.worker_socket = Some(dir.path().join("secret.sock"));
    let keys = Arc::new(KeyStore::ensure(dir.path()).unwrap());
    let path = format!("/mcp/{}", KeyStore::show(dir.path()).unwrap());
    let app = test::init_service(build_app(&cfg, keys)).await;
    let response = test::call_service(&app, ping(&path).to_request()).await;
    assert_unavailable(response, "unavailable").await;
}

#[actix_web::test]
#[serial_test::parallel]
async fn ping_uses_the_worker_and_fails_when_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let socket_dir = tempfile::tempdir().unwrap();
    let socket = socket_dir.path().join("w");
    let mut cfg = gateway_config(dir.path(), 120);
    cfg.worker_socket = Some(socket.clone());
    let keys = Arc::new(KeyStore::ensure(dir.path()).unwrap());
    let path = format!("/mcp/{}", KeyStore::show(dir.path()).unwrap());

    let sandbox = worker_config(socket_dir.path());
    let running = worker::WorkerState::new(&sandbox);
    let task = tokio::spawn(worker::run(sandbox));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !socket.exists() && !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let (factory, task) = if task.is_finished() {
        match task.await.unwrap() {
            Err(worker::WorkerError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
                writeln!(io::stderr().lock(),"Unix bind denied ({e}). Exercising MCP ping via in-process worker and Unix stream pairs.").unwrap();
            }
            result => panic!("worker stopped at startup: {result:?}"),
        }
        let isolated = running.clone();
        let mut client = WorkerClient::new(socket, Duration::from_secs(3));
        client.connector = Some(Box::new(move || {
            let (client, stream) = UnixStream::pair()?;
            let isolated = isolated.clone();
            tokio::spawn(async move { worker::handle(stream, isolated).await.unwrap() });
            Ok(client)
        }));
        (
            AppFactory::with_worker(&cfg, keys, Some(Arc::new(client))),
            None,
        )
    } else {
        (AppFactory::new(&cfg, keys), Some(task))
    };
    let app = test::init_service(factory.build()).await;
    assert_pong(test::call_service(&app, ping(&path).to_request()).await).await;
    if let Some(task) = task {
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    } else {
        running
            .isolated
            .store(false, std::sync::atomic::Ordering::Release);
    }
    assert_unavailable(
        test::call_service(&app, ping(&path).to_request()).await,
        "unavailable",
    )
    .await;
}

#[actix_web::test]
#[serial_test::parallel]
async fn invalid_worker_payloads_and_timeouts_never_fall_back() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = gateway_config(dir.path(), 120);
    let keys = Arc::new(KeyStore::ensure(dir.path()).unwrap());
    let path = format!("/mcp/{}", KeyStore::show(dir.path()).unwrap());
    for (case, code) in [
        ("id", "protocol"),
        ("version", "protocol"),
        ("text", "protocol"),
        ("remote", "internal"),
        ("timeout", "unavailable"),
    ] {
        let mut client = WorkerClient::new("secret.sock".into(), Duration::from_millis(200));
        client.connector = Some(Box::new(move || {
            let (client, mut stream) = UnixStream::pair()?;
            tokio::spawn(async move {
                let bytes = protocol::read_frame(&mut stream, 1024).await.unwrap();
                let request = protocol::decode_request(&bytes).unwrap();
                assert_eq!(request.id.len(), 32);
                assert!(
                    request
                        .id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                );
                assert_eq!(request.args, json!({}));
                let mut reply = json!({"v":1,"id":request.id,"ok":true,"result":{"text":"pong"}});
                match case {
                    "id" => reply["id"] = json!("wrong"),
                    "version" => reply["v"] = json!(2),
                    "text" => reply["result"]["text"] = json!(123),
                    "remote" => {
                        reply = json!({"v":1,"id":request.id,"ok":false,"error":{"code":"internal","message":"/secret/key"}})
                    }
                    "timeout" => return tokio::time::sleep(Duration::from_secs(1)).await,
                    _ => unreachable!(),
                }
                protocol::write_frame(&mut stream, &serde_json::to_vec(&reply).unwrap())
                    .await
                    .unwrap();
            });
            Ok(client)
        }));
        let factory = AppFactory::with_worker(&cfg, keys.clone(), Some(Arc::new(client)));
        let app = test::init_service(factory.build()).await;
        assert_unavailable(
            test::call_service(&app, ping(&path).to_request()).await,
            code,
        )
        .await;
    }
}
