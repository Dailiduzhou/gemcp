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

use config::Config;
use gateway::worker::{WorkerClient, WorkerError as ClientError};
use protocol::{ErrorCode, MAX_FRAME_BYTES, decode_response, read_frame, write_frame};
use serde_json::json;
use std::{
    fs,
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::Path,
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use worker::{WorkerError, isolation::IsolationReport};

const LIMIT: Duration = Duration::from_secs(4);

fn settings(path: &Path, target: SocketAddr) -> Config {
    Config {
        domain: String::new(),
        bind: [127, 0, 0, 1].into(),
        port: 8765,
        workers: None,
        log_level: "info".into(),
        key_dir: Default::default(),
        rate_limit_per_minute: 120,
        max_body_bytes: 65536,
        worker_socket: Some(path.into()),
        worker_timeout_secs: 3,
        forbidden_targets: vec![target],
        isolation_check_secs: 5,
    }
}

fn fallback(error: io::Error, kind: &str) {
    assert_eq!(
        error.kind(),
        io::ErrorKind::PermissionDenied,
        "{kind} bind failed: {error}"
    );
    writeln!(
        io::stderr().lock(),
        "{kind} bind denied ({error}). Using in-process worker coverage for {}.",
        std::thread::current().name().unwrap_or("test")
    )
    .unwrap();
}

async fn tcp_listener() -> Option<TcpListener> {
    match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => Some(listener),
        Err(error) => {
            fallback(error, "TCP");
            None
        }
    }
}

fn address(listener: &Option<TcpListener>) -> SocketAddr {
    listener
        .as_ref()
        .map(|l| l.local_addr().unwrap())
        .unwrap_or(([127, 0, 0, 1], 1).into())
}

#[tokio::test]
async fn reachable_target_refuses_startup_before_accept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w");
    let listener = tcp_listener().await;
    let target = address(&listener);
    let result = timeout(LIMIT, async {
        if listener.is_some() {
            match worker::run(settings(&path, target)).await {
                Err(WorkerError::Io(e)) => fallback(e, "Unix"),
                result => return result,
            }
        }
        worker::serve(
            || async { panic!("accepted before startup check") },
            move || async move {
                IsolationReport {
                    reachable: vec![target],
                }
            },
            LIMIT,
            std::future::pending(),
            || panic!("reported ready"),
        )
        .await
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(WorkerError::Isolation)));
    assert!(!path.exists());
}

#[tokio::test]
async fn non_socket_is_never_removed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w");
    fs::write(&path, "keep").unwrap();
    let result = worker::run(settings(&path, address(&None))).await;
    assert!(matches!(result, Err(WorkerError::NotSocket)));
    assert_eq!(fs::read_to_string(&path).unwrap(), "keep");
}

// The fallback replaces only bind/connect, the probe outcome and the OS signal.
struct Local {
    client: Arc<WorkerClient>,
    reachable: Arc<AtomicBool>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), WorkerError>>,
}

impl Local {
    fn start() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let rx = tokio::sync::Mutex::new(rx);
        let (stop, stopped) = oneshot::channel();
        let reachable = Arc::new(AtomicBool::new(false));
        let target = reachable.clone();
        let mut client = WorkerClient::new("unused".into(), LIMIT);
        client.connector = Some(Box::new(move || {
            let (client, worker) = UnixStream::pair()?;
            tx.send(worker).map_err(|_| io::ErrorKind::BrokenPipe)?;
            Ok(client)
        }));
        let task = tokio::spawn(async move {
            worker::serve(
                || async {
                    rx.lock()
                        .await
                        .recv()
                        .await
                        .ok_or(io::ErrorKind::BrokenPipe.into())
                },
                move || {
                    std::future::ready(IsolationReport {
                        reachable: if target.load(Ordering::Relaxed) {
                            vec![address(&None)]
                        } else {
                            vec![]
                        },
                    })
                },
                Duration::from_millis(50),
                async {
                    stopped.await.unwrap();
                    Ok(())
                },
                || {},
            )
            .await
        });
        Self {
            client: Arc::new(client),
            reachable,
            stop,
            task,
        }
    }

    async fn shutdown(self) {
        self.stop.send(()).unwrap();
        timeout(LIMIT, self.task).await.unwrap().unwrap().unwrap();
    }
}

async fn exercise(client: Arc<WorkerClient>) {
    let ping = client.call("ping", json!({})).await.unwrap();
    assert_eq!(
        ping,
        json!({"text":"pong","version":env!("CARGO_PKG_VERSION"),"isolated":true})
    );
    let info = client.call("info", json!({})).await.unwrap();
    assert_eq!(
        info,
        json!({"version":env!("CARGO_PKG_VERSION"),"isolated":true,"workspace":"/workspace","cache":"/cache"})
    );
    let error = client.call("nope", json!({})).await.unwrap_err();
    assert!(matches!(error, ClientError::Remote {code, ..} if code=="unknown_op"));
    let error = client.call("ping", json!([])).await.unwrap_err();
    assert!(matches!(error, ClientError::Remote {code, ..} if code=="bad_request"));

    let mut stream = client.connect().await.unwrap();
    write_frame(&mut stream, br#"{"v":2,"id":"test","op":"ping","args":{}}"#)
        .await
        .unwrap();
    let reply = decode_response(&read_frame(&mut stream, MAX_FRAME_BYTES).await.unwrap()).unwrap();
    assert_eq!(reply.id.as_deref(), Some("test"));
    assert_eq!(reply.error.unwrap().code, ErrorCode::UnsupportedVersion);

    let mut stream = client.connect().await.unwrap();
    stream.write_u32(MAX_FRAME_BYTES as u32 + 1).await.unwrap();
    let reply = decode_response(&read_frame(&mut stream, MAX_FRAME_BYTES).await.unwrap()).unwrap();
    assert_eq!(reply.id, None);
    assert_eq!(reply.error.unwrap().code, ErrorCode::TooLarge);
    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);

    let calls: Vec<_> = (0..9)
        .map(|_| {
            let client = client.clone();
            tokio::spawn(async move { client.call("ping", json!({})).await.unwrap() })
        })
        .collect();
    for call in calls {
        assert_eq!(call.await.unwrap()["text"], "pong");
    }

    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(client.connect().await.unwrap());
    }
    let mut excess = client.connect().await.unwrap();
    assert_eq!(excess.read(&mut [0]).await.unwrap(), 0);
    for mut stream in held {
        write_frame(&mut stream, br#"{"v":1,"id":"x","op":"ping","args":{}}"#)
            .await
            .unwrap();
        assert!(
            decode_response(&read_frame(&mut stream, MAX_FRAME_BYTES).await.unwrap())
                .unwrap()
                .ok
        );
    }
}

#[tokio::test]
async fn worker_roundtrips_stale_socket_and_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w");
    let target = address(&tcp_listener().await);
    match UnixListener::bind(&path) {
        Ok(stale) => drop(stale),
        Err(error) => {
            fallback(error, "Unix");
            let local = Local::start();
            timeout(LIMIT, exercise(local.client.clone()))
                .await
                .unwrap();
            local.shutdown().await;
            return;
        }
    }
    let client = Arc::new(WorkerClient::new(path.clone(), LIMIT));
    tokio::select! {
        biased;
        result = worker::run(settings(&path, target)) => panic!("worker exited: {result:?}"),
        _ = async {
            timeout(LIMIT, exercise(client)).await.unwrap();
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o660);
        } => (),
    }
    assert!(!path.exists());
}

async fn wait_for_state(client: &WorkerClient, isolated: bool) {
    timeout(Duration::from_secs(9), async {
        loop {
            match client.call("ping", json!({})).await {
                Ok(value) if isolated => {
                    assert_eq!(value["text"], "pong");
                    break;
                }
                Err(ClientError::Remote { code, message }) if !isolated => {
                    assert_eq!(code, "unavailable");
                    assert_eq!(message, "sandbox quarantined: isolation check failed");
                    for op in ["info", "unknown"] {
                        assert!(matches!(client.call(op,json!({})).await,
                            Err(ClientError::Remote {code, ..}) if code=="unavailable"));
                    }
                    break;
                }
                Ok(_) | Err(ClientError::Remote { .. }) => sleep(Duration::from_millis(20)).await,
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn periodic_quarantine_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w");
    let listener = tcp_listener().await;
    let addr = address(&listener);
    if listener.is_some() {
        drop(listener);
        match UnixListener::bind(&path) {
            Ok(stale) => {
                drop(stale);
                let client = WorkerClient::new(path.clone(), LIMIT);
                tokio::select! {
                    biased;
                    result = worker::run(settings(&path, addr)) => panic!("worker exited: {result:?}"),
                    _ = async {
                        wait_for_state(&client, true).await;
                        let listener = TcpListener::bind(addr).await.unwrap();
                        wait_for_state(&client, false).await;
                        drop(listener);
                        wait_for_state(&client, true).await;
                    } => (),
                }
                return;
            }
            Err(error) => fallback(error, "Unix"),
        }
    }
    let local = Local::start();
    wait_for_state(&local.client, true).await;
    local.reachable.store(true, Ordering::Relaxed);
    wait_for_state(&local.client, false).await;
    local.reachable.store(false, Ordering::Relaxed);
    wait_for_state(&local.client, true).await;
    local.shutdown().await;
}

// A failed assertion must not leave a worker running outside the test.
struct WorkerProcess(Child);

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[tokio::test]
async fn sigterm_drains_and_unlinks_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run/w");
    let test_path = dir.path().join("probe");
    if let Err(error) = UnixListener::bind(test_path) {
        fallback(error, "Unix");
        let local = Local::start();
        wait_for_state(&local.client, true).await;
        let mut stream = local.client.connect().await.unwrap();
        sleep(Duration::from_millis(20)).await;
        let shutdown = tokio::spawn(local.shutdown());
        sleep(Duration::from_millis(20)).await;
        assert!(!shutdown.is_finished());
        write_frame(&mut stream, br#"{"v":1,"id":"test","op":"ping","args":{}}"#)
            .await
            .unwrap();
        let frame = read_frame(&mut stream, MAX_FRAME_BYTES).await.unwrap();
        assert!(decode_response(&frame).unwrap().ok);
        shutdown.await.unwrap();
        return;
    }
    let target = address(&tcp_listener().await);
    let child = Command::new(env!("CARGO_BIN_EXE_gemcp"))
        .env_clear()
        .env("GEMCP_WORKER_SOCKET", &path)
        .env("GEMCP_FORBIDDEN_TARGETS", target.to_string())
        .env("GEMCP_KEY_DIR", "")
        .arg("worker")
        .spawn()
        .unwrap();
    let mut process = WorkerProcess(child);
    let child = &mut process.0;
    let result = timeout(LIMIT, async {
        while !path.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let client = WorkerClient::new(path.clone(), LIMIT);
        wait_for_state(&client, true).await;
        assert_eq!(
            fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        let mut stream = client.connect().await.unwrap();
        sleep(Duration::from_millis(50)).await;
        assert!(
            Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        sleep(Duration::from_millis(50)).await;
        write_frame(&mut stream, br#"{"v":1,"id":"test","op":"ping","args":{}}"#)
            .await
            .unwrap();
        let frame = read_frame(&mut stream, MAX_FRAME_BYTES).await.unwrap();
        assert!(decode_response(&frame).unwrap().ok);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(result.unwrap().success());
    assert!(!path.exists());
}
