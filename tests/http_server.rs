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

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    sync::Arc,
    time::Duration,
};

use actix_web::{
    HttpServer,
    dev::ServerHandle,
    rt,
    test::{self, TestRequest},
};
use config::Config;
use gateway::{AppFactory, health::healthcheck};
use key::KeyStore;

struct Server {
    addr: SocketAddr,
    handle: ServerHandle,
    task: rt::task::JoinHandle<std::io::Result<()>>,
}

fn factory(dir: &Path, limit: u32) -> AppFactory {
    let cfg = Config {
        domain: "localhost".into(),
        bind: [127, 0, 0, 1].into(),
        port: 8765,
        workers: Some(2),
        log_level: "info".into(),
        key_dir: dir.into(),
        rate_limit_per_minute: limit,
        worker_socket: None,
        worker_timeout_secs: 30,
        forbidden_targets: Vec::new(),
        isolation_check_secs: 30,
        max_body_bytes: 65536,
        max_output_bytes: 32768,
        max_jobs: 2,
        command_wait_secs: 5,
        command_timeout_secs: 600,
        workspace_dir: dir.into(),
        cache_dir: dir.join("cache"),
    };
    AppFactory::new(&cfg, Arc::new(KeyStore::ensure(dir).unwrap()))
}

impl Server {
    fn start(factory: AppFactory) -> Option<Self> {
        let server = match HttpServer::new(move || factory.build())
            .workers(2)
            .bind(("127.0.0.1", 0))
        {
            Ok(server) => server,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // Keep the fallback visible even when libtest captures successful test output.
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "Loopback bind denied ({e}). Running in-process Actix coverage only, TCP and probe unverified."
                );
                return None;
            }
            Err(e) => panic!("loopback bind failed: {e}"),
        };
        let addr = server.addrs()[0];
        let server = server.run();
        Some(Self {
            addr,
            handle: server.handle(),
            task: rt::spawn(server),
        })
    }

    async fn stop(self) {
        self.handle.stop(true).await;
        self.task.await.unwrap().unwrap();
    }

    fn ping(&self, key: &str) -> rt::task::JoinHandle<()> {
        let addr = self.addr;
        let key = key.to_owned();
        tokio::task::spawn_blocking(move || {
            let response = call(addr, &key);
            assert!(response.starts_with("HTTP/1.1 200 "));
            let (_, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(body.contains(r#""text":"pong""#));
        })
    }
}

const PING: &str =
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ping","arguments":{}}}"#;

fn call(addr: SocketAddr, key: &str) -> String {
    let body = PING;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "POST /mcp/{key} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[actix_web::test]
async fn two_workers_share_budget_across_sequential_and_concurrent_calls() {
    let dir = tempfile::tempdir().unwrap();
    let shared = factory(dir.path(), 30);
    let key = KeyStore::show(dir.path()).unwrap();
    let Some(server) = Server::start(shared.clone()) else {
        exercise_workers(shared, &key).await;
        return;
    };
    for _ in 0..20 {
        server.ping(&key).await.unwrap();
    }
    let calls: Vec<_> = (0..10).map(|_| server.ping(&key)).collect();
    for task in calls {
        task.await.unwrap();
    }
    let addr = server.addr;
    let response = tokio::task::spawn_blocking(move || call(addr, &key))
        .await
        .unwrap();
    server.stop().await;
    assert!(response.starts_with("HTTP/1.1 429 "));
}

#[actix_web::test]
async fn restart_preserves_the_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let initial = factory(dir.path(), 120);
    let key = KeyStore::show(dir.path()).unwrap();
    let Some(first) = Server::start(initial.clone()) else {
        local_calls(initial, &key, 1, 0).await;
        local_calls(factory(dir.path(), 120), &key, 1, 0).await;
        return;
    };
    first.ping(&key).await.unwrap();
    first.stop().await;

    let second = Server::start(factory(dir.path(), 120)).expect("could not rebind");
    second.ping(&key).await.unwrap();
    let addr = second.addr;
    tokio::task::spawn_blocking(move || healthcheck(addr))
        .await
        .unwrap()
        .unwrap();
    second.stop().await;
}

// For environments that prohibit listening sockets, exercise the same factory on
// two independent Actix runtimes and check that they share one client budget.
fn local_request(key: &str) -> TestRequest {
    TestRequest::post()
        .uri(&format!("/mcp/{key}"))
        .insert_header(("host", "localhost"))
        .insert_header(("content-type", "application/json"))
        .insert_header(("accept", "application/json, text/event-stream"))
        .set_payload(PING)
}

async fn local_calls(factory: AppFactory, key: &str, sequential: usize, concurrent: usize) {
    let app = std::rc::Rc::new(test::init_service(factory.build()).await);
    let ping = || {
        let app = app.clone();
        let req = local_request(key).to_request();
        async move {
            let response = test::call_service(&*app, req).await;
            assert_eq!(response.status(), 200);
            let body: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(body["result"]["content"][0]["text"], "pong");
        }
    };
    for _ in 0..sequential {
        ping().await;
    }
    let calls: Vec<_> = (0..concurrent).map(|_| rt::spawn(ping())).collect();
    for call in calls {
        call.await.unwrap();
    }
}

async fn exercise_workers(shared: AppFactory, key: &str) {
    local_calls(shared.clone(), key, 20, 0).await;
    let other = shared.clone();
    let credential = key.to_string();
    let worker = tokio::task::spawn_blocking(move || {
        rt::System::new().block_on(local_calls(other, &credential, 0, 5));
    });
    local_calls(shared.clone(), key, 0, 5).await;
    worker.await.unwrap();
    let app = test::init_service(shared.build()).await;
    let response = test::call_service(&app, local_request(key).to_request()).await;
    assert_eq!(response.status(), 429);
}
