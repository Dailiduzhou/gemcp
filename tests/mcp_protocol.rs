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
use config::Config;
use gateway::{AppFactory, worker::WorkerClient};
use gateway::{build_app, ping::PingService};
use key::KeyStore;
use rmcp::ServerHandler;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tempfile::TempDir;
use tokio::net::UnixStream;

const MAX_BODY: usize = 1024;

fn gateway_config(dir: &Path, limit: u32) -> Config {
    Config {
        domain: "localhost".into(),
        bind: [127, 0, 0, 1].into(),
        port: 8765,
        workers: None,
        log_level: "info".into(),
        key_dir: dir.into(),
        rate_limit_per_minute: limit,
        worker_socket: None,
        worker_timeout_secs: 30,
        forbidden_targets: Vec::new(),
        isolation_check_secs: 30,
        max_body_bytes: MAX_BODY,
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
            PingService::new()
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
async fn only_ping_is_advertised_and_arguments_are_ignored() {
    let (_dir, path, send) = setup(120).await;
    let body = rpc(send(list(&path)).await, 2).await;
    let result = &body["result"];
    assert!(result.get("nextCursor").is_none());
    let tools = result["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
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
    logs.rewind().unwrap();
    let mut text = String::new();
    logs.read_to_string(&mut text).unwrap();
    assert!(text.contains("tool_called name=ping"));
    assert!(text.contains("key rejected"));
    for forbidden in [
        key,
        &bad,
        "/mcp/",
        "query-secret",
        "argument-secret",
        "token-secret",
        "header-secret",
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

    let mut sandbox = gateway_config(socket_dir.path(), 120);
    sandbox.worker_socket = Some(socket.clone());
    sandbox.forbidden_targets = vec![([127, 0, 0, 1], 1).into()];
    let task = tokio::spawn(worker::run(sandbox));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !socket.exists() && !task.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let running = Arc::new(AtomicBool::new(true));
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
            tokio::spawn(async move { worker::handle(stream, &isolated).await.unwrap() });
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
        running.store(false, std::sync::atomic::Ordering::Release);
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
