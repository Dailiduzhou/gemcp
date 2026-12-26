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

use config::{ForbiddenTargets, JobLimits, WorkerConfig};
use gateway::{
    tools::GemcpService,
    worker::{WorkerClient, WorkerError as ClientError},
};
use protocol::{ErrorCode, MAX_FRAME_BYTES, decode_response, read_frame, write_frame};
use serde_json::{Value, json};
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

fn settings(path: &Path, target: SocketAddr) -> WorkerConfig {
    WorkerConfig {
        max_output_bytes: 32768,
        jobs: JobLimits {
            max_jobs: 1,
            wait_secs: 1,
            timeout_secs: 10,
        },
        workspace_dir: path.parent().unwrap().into(),
        cache_dir: path.parent().unwrap().join("cache"),
        worker_socket: path.into(),
        forbidden_targets: ForbiddenTargets::try_new(vec![target]).unwrap(),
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
            worker::WorkerState::new(&settings(&path, target)),
            || async { panic!("accepted before startup check") },
            move || async move {
                IsolationReport {
                    probe_failed: false,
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
    dir: tempfile::TempDir,
    client: Arc<WorkerClient>,
    reachable: Arc<AtomicBool>,
    fail_monitor: Arc<AtomicBool>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), WorkerError>>,
}

impl Local {
    fn start() -> Self {
        Self::with_limits(1, 1, LIMIT)
    }

    fn with_limits(max_jobs: usize, wait_secs: u64, client_timeout: Duration) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = settings(&dir.path().join("w"), address(&None));
        cfg.jobs.max_jobs = max_jobs;
        cfg.jobs.wait_secs = wait_secs;
        let state = worker::WorkerState::new(&cfg);
        let (tx, rx) = mpsc::unbounded_channel();
        let rx = tokio::sync::Mutex::new(rx);
        let (stop, stopped) = oneshot::channel();
        let reachable = Arc::new(AtomicBool::new(false));
        let target = reachable.clone();
        let fail_monitor = Arc::new(AtomicBool::new(false));
        let failed = fail_monitor.clone();
        let mut client = WorkerClient::new("unused".into(), client_timeout);
        client.connector = Some(Box::new(move || {
            let (client, worker) = UnixStream::pair()?;
            tx.send(worker).map_err(|_| io::ErrorKind::BrokenPipe)?;
            Ok(client)
        }));
        let task = tokio::spawn(async move {
            worker::serve(
                state,
                || async {
                    rx.lock()
                        .await
                        .recv()
                        .await
                        .ok_or(io::ErrorKind::BrokenPipe.into())
                },
                move || {
                    assert!(!failed.load(Ordering::Relaxed), "simulated monitor failure");
                    std::future::ready(IsolationReport {
                        probe_failed: false,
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
            dir,
            client: Arc::new(client),
            reachable,
            fail_monitor,
            stop,
            task,
        }
    }

    async fn shutdown(self) {
        self.stop.send(()).unwrap();
        timeout(LIMIT, self.task).await.unwrap().unwrap().unwrap();
    }
}

async fn exercise(client: Arc<WorkerClient>, dir: &Path) {
    let ping = client.call("ping", json!({})).await.unwrap();
    assert_eq!(
        ping,
        json!({"text":"pong","version":env!("CARGO_PKG_VERSION"),"isolated":true})
    );
    let info = client.call("info", json!({})).await.unwrap();
    assert_eq!(
        info,
        json!({"version":env!("CARGO_PKG_VERSION"),"isolated":true,"workspace":dir,"cache":dir.join("cache")})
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

async fn create_stale_socket(path: &Path) -> io::Result<()> {
    let stale = UnixListener::bind(path)?;
    drop(stale);
    // Parallel tests using Command::pre_exec can briefly hold the inherited
    // fd between fork() and exec() before O_CLOEXEC closes it.
    timeout(LIMIT, async {
        loop {
            match std::os::unix::net::UnixStream::connect(path) {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
                _ => sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stale socket stayed active"))?
}

#[tokio::test]
async fn worker_roundtrips_stale_socket_and_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w");
    let target = address(&tcp_listener().await);
    if let Err(error) = create_stale_socket(&path).await {
        fallback(error, "Unix");
        let local = Local::start();
        timeout(LIMIT, exercise(local.client.clone(), local.dir.path()))
            .await
            .unwrap();
        local.shutdown().await;
        return;
    }
    let client = Arc::new(WorkerClient::new(path.clone(), LIMIT));
    tokio::select! {
        biased;
        result = worker::run(settings(&path, target)) => panic!("worker exited: {result:?}"),
        _ = async {
            timeout(LIMIT, exercise(client,dir.path())).await.unwrap();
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
                    for op in ["info", "unknown", "web_fetch"] {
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
        match create_stale_socket(&path).await {
            Ok(()) => {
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
        .env("GEMCP_WORKSPACE_DIR", dir.path())
        .env("GEMCP_CACHE_DIR", dir.path().join("cache"))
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
        let job = client
            .call("exec_command", json!({"command":TREE, "background":true}))
            .await
            .unwrap();
        assert_eq!(job["structured"]["status"], "running");
        let pids = group_pids(dir.path()).await;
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
                group_gone(pids).await;
                break status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(result.unwrap().success());
    assert!(!path.exists());
}

struct Files {
    dir: tempfile::TempDir,
    client: WorkerClient,
}

impl Files {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = worker::WorkerState::new(&settings(&dir.path().join("w"), address(&None)));
        let mut client = WorkerClient::new("unused".into(), Duration::from_secs(15));
        client.connector = Some(Box::new(move || {
            let (client, stream) = UnixStream::pair()?;
            let state = state.clone();
            tokio::spawn(async move { worker::handle(stream, state).await.unwrap() });
            Ok(client)
        }));
        Self { dir, client }
    }
    fn put(&self, path: &str, bytes: impl AsRef<[u8]>) {
        let path = self.dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    async fn run(&self, op: &str, args: Value) -> Value {
        let result = self.client.call(op, args.clone()).await.unwrap();
        assert_eq!(result["ok"], true, "{op}: {result}");
        let text = result["text"].as_str().unwrap();
        let max = args["max_output_bytes"]
            .as_u64()
            .unwrap_or(32768)
            .clamp(1024, 1048576);
        assert!(text.len() <= max as usize);
        assert!(!text.contains(self.dir.path().to_str().unwrap()));
        result
    }
    async fn error(&self, op: &str, args: Value, code: &str) {
        let result = self.client.call(op, args).await.unwrap();
        assert_eq!(result["ok"], false, "{op}: {result}");
        assert_eq!(result["error"]["code"], code, "{op}: {result}");
        assert!(!result["error"]["message"].as_str().unwrap().contains('/'));
    }

    async fn finished(&self, job: &Value) -> Value {
        timeout(LIMIT, async {
            let mut data = job.clone();
            while data["status"] == "running" {
                sleep(Duration::from_millis(20)).await;
                data = self
                    .run("job_status", json!({"job_id":job["job_id"]}))
                    .await["structured"]
                    .take();
            }
            data
        })
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn escaped_worker_result_over_frame_limit_returns_a_static_error() {
    let f = Files::new();
    f.put("controls", vec![1; 400_000]);
    let error = f
        .client
        .call(
            "read_files",
            json!({"files":[{"path":"controls"}],"max_output_bytes":1048576}),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ClientError::Remote {code, message}
        if code == "too_large" && message == ErrorCode::TooLarge.message()));
}

#[tokio::test]
async fn web_fetch_rejects_bad_arguments_and_non_public_literals() {
    let f = Files::new();
    for args in [
        json!({}),
        json!({"url":null}),
        json!({"url":123}),
        json!({"url":""}),
        json!({"url":"http://203.0.113.1","method":"POST"}),
        json!({"url":"http://203.0.113.1","max_output_bytes":-1}),
        json!({"url":"http://203.0.113.1","max_output_bytes":null}),
    ] {
        f.error("web_fetch", args, "invalid_arguments").await;
    }
    for url in [
        "not a URL",
        "file:///private",
        "https://user:secret@example.test/",
        "http://example.test:8080/",
    ] {
        f.error("web_fetch", json!({"url":url}), "invalid_url")
            .await;
    }
    for url in [
        "http://203.0.113.1/",
        "http://[::1]/",
        "https://[::ffff:192.0.2.1]/",
        "http://127.1/",
    ] {
        f.error("web_fetch", json!({"url":url}), "blocked_target")
            .await;
    }
}

#[tokio::test]
async fn web_fetch_without_workspace_follows_pinned_redirect_and_limits_text() {
    use std::{net::Ipv4Addr, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = settings(&dir.path().join("w"), address(&None));
    cfg.workspace_dir = dir.path().join("missing");
    let mut state = worker::WorkerState::new(&cfg);
    let program = dir.path().join("fake-curl");
    // Synthetic address immediately beyond TEST-NET-3, only given to the script.
    let ip = Ipv4Addr::from_bits(Ipv4Addr::new(203, 0, 113, 255).to_bits() + 1);
    fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
test "$1" = --disable
while [ "$1" != -- ]; do
    case "$1" in
        -D) shift; test "$1" = - ;;
        --resolve) shift; pin=$1 ;;
        --max-filesize|--location|-L) exit 1 ;;
    esac
    shift
done
test "$pin" = "example.test:443:{ip}"
case "$2" in
    https://example.test/start)
        printf 'HTTP/1.1 302 Found\r\nLocation: /end\r\nContent-Length: 99999999\r\nSet-Cookie: secret\r\n\r\n'
        exec sleep 30 ;;
    https://example.test/end)
        printf 'HTTP/2 200\r\nContent-Type: text/html; charset=utf-8\r\n\r\n'
        printf '<script>secret</script><p>A &amp; B</p><div>%s</div>' '{}' ;;
    *) exit 1 ;;
esac
"#,
            "界".repeat(600)
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    Arc::get_mut(&mut state).unwrap().web_fixture = Some((program, ip.into()));
    let mut client = WorkerClient::new("unused".into(), LIMIT);
    client.connector = Some(Box::new(move || {
        let (client, stream) = UnixStream::pair()?;
        let state = state.clone();
        tokio::spawn(async move { worker::handle(stream, state).await.unwrap() });
        Ok(client)
    }));
    for (args, clipped) in [
        (
            json!({"url":"https://example.test/start","max_output_bytes":1}),
            true,
        ),
        (json!({"url":"https://example.test/start"}), false),
    ] {
        let result = client.call("web_fetch", args).await.unwrap();
        assert_eq!(result["ok"], true, "{result}");
        let data = &result["structured"];
        assert_eq!(data["url"], "https://example.test/start");
        assert_eq!(data["final_url"], "https://example.test/end");
        assert_eq!(data["status"], 200);
        assert_eq!(data["redirects"], 1);
        assert_eq!(data["content_type"], "text/html");
        assert_eq!(data["truncated"], clipped);
        assert!(data.get("text").is_none());
        let text = result["text"].as_str().unwrap();
        assert!(text.starts_with("source: https://example.test/end\n"));
        assert!(text.contains("[untrusted web content]\n---\nA & B"));
        assert!(!result.to_string().contains("secret"));
        assert_eq!(text.ends_with("[truncated]"), clipped);
        assert_eq!(text.len() <= 1024, clipped);
    }
}

#[tokio::test]
async fn job_arguments_and_workspace_directory() {
    use std::os::unix::fs::symlink;
    let f = Files::new();
    f.put("nested/file", "ok");
    symlink("nested", f.dir.path().join("alias")).unwrap();
    for args in [
        json!({}),
        json!({"command":""}),
        json!({"command":"\0"}),
        json!({"command":1}),
        json!({"command":"true","extra":"x"}),
        json!({"command":"true","background":1}),
        json!({"command":"true","cwd":null}),
        json!({"command":"true","cwd":""}),
        json!({"command":"true","cwd":"nested/file"}),
        json!({"command":"true","timeout_secs":0}),
        json!({"command":"true","timeout_secs":1801}),
        json!({"command":"true","timeout_secs":"1"}),
        json!({"command":"true","wait_budget_ms":null}),
        json!({"command":"true","wait_budget_ms":-1}),
        json!({"command":"true","wait_budget_ms":"20"}),
        json!({"command":"true","wait_budget_ms":0.5}),
        json!({"command":"true","wait_budget_ms":60001,"background":true}),
    ] {
        f.error("exec_command", args, "invalid_arguments").await;
    }
    for cwd in ["..", "/tmp", "alias", "alias/subdir"] {
        f.error(
            "exec_command",
            json!({"command":"true","cwd":cwd}),
            "outside_workspace",
        )
        .await;
    }
    f.error(
        "exec_command",
        json!({"command":"true","cwd":"missing"}),
        "not_found",
    )
    .await;
    for op in ["job_status", "job_cancel"] {
        f.error(op, json!({"job_id":"missing"}), "unknown_job")
            .await;
        for args in [
            json!({}),
            json!({"job_id":""}),
            json!({"job_id":1}),
            json!({"job_id":"x","unknown":1}),
        ] {
            f.error(op, args, "invalid_arguments").await;
        }
    }
    f.error(
        "job_cancel",
        json!({"job_id":"x","cursor":0}),
        "invalid_arguments",
    )
    .await;
    let r = f.run("exec_command", json!({"cwd":"nested","command":
        "test ! -t 0 && ! read line && cat file && echo \"$HOME $TERM $PAGER $GIT_PAGER $CARGO_TERM_COLOR\""
    })).await;
    let job = &r["structured"];
    assert_eq!(job["output"], "ok/tmp dumb cat cat never\n");
    for cursor in [
        json!("-1"),
        json!(-1),
        json!(false),
        json!(null),
        json!("+1"),
        json!(""),
        json!(0.5),
        json!("18446744073709551616"),
        json!(1000),
    ] {
        f.error(
            "job_status",
            json!({"job_id":job["job_id"],"cursor":cursor}),
            "invalid_arguments",
        )
        .await;
    }
}

#[tokio::test]
async fn job_exit_codes_combined_output_and_idempotent_cancel() {
    let f = Files::new();
    let result = f
        .run(
            "exec_command",
            json!({"command":"printf out; printf err >&2"}),
        )
        .await;
    let job = &result["structured"];
    let id = job["job_id"].as_str().unwrap();
    assert!(id.starts_with("job_") && id.len() <= 64);
    assert!(id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
    assert_eq!(job["status"], "completed");
    assert_eq!(job["exit_code"], 0);
    assert!(matches!(job["output"].as_str(), Some("outerr" | "errout")));
    assert_eq!(job["next_cursor"], "6");
    assert_eq!(job["dropped_bytes"], 0);
    assert!(result["text"].as_str().unwrap().contains("exit_code=0"));
    let cancelled = f.run("job_cancel", json!({"job_id":job["job_id"]})).await;
    assert_eq!(cancelled, result);
    let end = f
        .run("job_status", json!({"job_id":job["job_id"],"cursor":6}))
        .await;
    let mut expected = job.clone();
    expected["output"] = json!("");
    assert_eq!(end["structured"], expected);
    let bad = f.run("exec_command", json!({"command":"exit 37"})).await;
    assert_ne!(bad["structured"]["job_id"], id);
    assert_eq!(bad["structured"]["status"], "failed");
    assert_eq!(bad["structured"]["exit_code"], 37);
    let signal = f
        .run("exec_command", json!({"command":"kill -TERM $$"}))
        .await;
    assert_eq!(signal["structured"]["status"], "failed");
    assert_eq!(signal["structured"]["signal"], libc::SIGTERM);
}

#[tokio::test]
async fn job_ids_do_not_alias_across_workers() {
    let first = Files::new();
    let old = first.run("exec_command", json!({"command":"true"})).await;
    drop(first);
    let second = Files::new();
    let new = second.run("exec_command", json!({"command":"true"})).await;
    let old_id = &old["structured"]["job_id"];
    assert_ne!(old_id, &new["structured"]["job_id"]);
    second
        .error("job_status", json!({"job_id":old_id}), "unknown_job")
        .await;
}

#[tokio::test]
async fn job_foreground_wait_respects_worker_budget() {
    let f = Files::new();
    let start = tokio::time::Instant::now();
    let result = timeout(
        Duration::from_millis(850),
        f.run(
            "exec_command",
            json!({"command":"sleep 5", "wait_budget_ms":80}),
        ),
    )
    .await
    .unwrap();
    assert!(start.elapsed() >= Duration::from_millis(75));
    let job = &result["structured"];
    assert_eq!(job["status"], "running");
    f.run("job_cancel", json!({"job_id":job["job_id"]})).await;
}

#[tokio::test]
async fn gateway_overrides_client_wait_and_returns_a_manageable_job() {
    let local = Local::with_limits(1, 60, Duration::from_secs(2));
    let gateway = GemcpService::new(Some(local.client.clone()), 32768);
    let result = timeout(
        Duration::from_secs(2),
        gateway.invoke(
            "exec_command",
            json!({"command":"sleep 5", "wait_budget_ms":60000}),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let job = result.structured_content.unwrap();
    assert_eq!(job["status"], "running");
    let id = job["job_id"].as_str().unwrap();
    for (op, expected) in [("job_status", "running"), ("job_cancel", "cancelled")] {
        let result = gateway.invoke(op, json!({"job_id":id})).await.unwrap();
        let data = result.structured_content.unwrap();
        assert_eq!(data["job_id"], id);
        assert_eq!(data["status"], expected);
    }
    local.shutdown().await;
}

#[tokio::test]
async fn job_foreground_wait_continues_without_restarting() {
    let f = Files::new();
    let start = tokio::time::Instant::now();
    let response = f.run("exec_command", json!({"command":
        "echo started >> starts; printf before; while [ ! -f proceed ]; do sleep 0.05; done; printf after"
    })).await;
    let job = &response["structured"];
    assert!(start.elapsed() >= Duration::from_millis(950));
    assert_eq!(job["status"], "running");
    assert_eq!(job["output"], "before");
    f.error("exec_command", json!({"command":"true"}), "busy")
        .await;
    f.put("proceed", "");
    let done = f.finished(job).await;
    assert_eq!(done["status"], "completed");
    assert_eq!(done["output"], "beforeafter");
    assert_eq!(
        fs::read_to_string(f.dir.path().join("starts")).unwrap(),
        "started\n"
    );
    let rest = f
        .run(
            "job_status",
            json!({"job_id":job["job_id"],"cursor":job["next_cursor"]}),
        )
        .await;
    assert_eq!(rest["structured"]["output"], "after");
    assert_eq!(rest["structured"]["next_cursor"], "11");
}

// Let the shell exit on TERM while its descendant ignores it and holds
// the output pipe open. The runner must still escalate for the whole group.
const TREE: &str = "trap '' TERM; sleep 10 & pid=$!; trap - TERM; echo $$ $pid > pids; wait";

async fn group_pids(dir: &Path) -> (i32, i32) {
    timeout(LIMIT, async {
        loop {
            if let Ok(data) = fs::read_to_string(dir.join("pids"))
                && let Some((leader, child)) = data.trim().split_once(' ')
            {
                return (leader.parse().unwrap(), child.parse().unwrap());
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn group_gone((leader, child): (i32, i32)) {
    for pid in [leader, child] {
        assert!(pid > 1);
        timeout(Duration::from_secs(1), async {
            loop {
                // SAFETY: signal zero only checks existence. Ignore a PID
                // recycled into an unrelated group, and never signal it.
                if unsafe { libc::kill(pid, 0) } < 0 {
                    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
                    break;
                }
                let group = unsafe { libc::getpgid(pid) };
                if group > 0 && group != leader {
                    break;
                }
                // An unreaped orphan still has a PID but cannot run. The
                // command name in /proc stat may itself contain parentheses.
                #[cfg(target_os = "linux")]
                match fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Ok(stat)
                        if stat
                            .rsplit_once(')')
                            .is_some_and(|(_, rest)| rest.starts_with(" Z ")) =>
                    {
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                    _ => {}
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("command process still in group");
    }
}

#[tokio::test]
async fn job_background_busy_cancel_and_reuse() {
    let f = Files::new();
    let r = timeout(
        Duration::from_millis(900),
        f.run("exec_command", json!({"command":TREE,"background":true})),
    )
    .await
    .unwrap();
    let job = &r["structured"];
    assert_eq!(job["status"], "running");
    let pids = group_pids(f.dir.path()).await;
    assert_eq!(unsafe { libc::getpgid(pids.1) }, pids.0);
    f.error("exec_command", json!({"command":"true"}), "busy")
        .await;
    let result = f.run("job_cancel", json!({"job_id":job["job_id"]})).await;
    assert_eq!(result["structured"]["status"], "cancelled");
    assert_eq!(
        f.run("exec_command", json!({"command":"true"})).await["structured"]["status"],
        "completed"
    );
    group_gone(pids).await;
}

#[tokio::test]
async fn job_timeout_kills_remaining_group() {
    let f = Files::new();
    let r = f
        .run(
            "exec_command",
            json!({"command":TREE,"timeout_secs":1,"background":true}),
        )
        .await;
    let pids = group_pids(f.dir.path()).await;
    let done = f.finished(&r["structured"]).await;
    assert_eq!(done["status"], "timed_out");
    assert!(done["elapsed_ms"].as_u64().unwrap() >= 1000);
    group_gone(pids).await;
}

#[tokio::test]
async fn job_normal_exit_reaps_remaining_group() {
    let f = Files::new();
    let r = f
        .run(
            "exec_command",
            json!({"command":"sleep 10 & echo $$ $! > pids; exit 0"}),
        )
        .await;
    assert_eq!(r["structured"]["status"], "completed");
    group_gone(group_pids(f.dir.path()).await).await;
}

#[tokio::test]
async fn quarantine_stops_background_and_in_flight_foreground_jobs() {
    let local = Local::with_limits(2, 60, LIMIT);
    let client = &local.client;
    let background = client
        .call("exec_command", json!({"command":TREE,"background":true}))
        .await
        .unwrap();
    let pids = group_pids(local.dir.path()).await;
    let foreground = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .call(
                    "exec_command",
                    json!({"command":"touch started; exec sleep 10"}),
                )
                .await
                .unwrap()
        }
    });
    timeout(Duration::from_millis(2500), async {
        while !local.dir.path().join("started").exists() {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(!foreground.is_finished());
        local.reachable.store(true, Ordering::Relaxed);
        wait_for_state(client, false).await;
        assert!(matches!(
            client.call("exec_command", json!({"command":"true"})).await,
            Err(ClientError::Remote {code, ..}) if code=="unavailable"
        ));
        let result = foreground.await.unwrap();
        assert_eq!(result["structured"]["status"], "cancelled");
        group_gone(pids).await;
        local.reachable.store(false, Ordering::Relaxed);
        wait_for_state(client, true).await;
        let id = &background["structured"]["job_id"];
        let status = client
            .call("job_status", json!({"job_id":id}))
            .await
            .unwrap();
        assert_eq!(status["structured"]["status"], "cancelled");
        let new = client
            .call("exec_command", json!({"command":"true"}))
            .await
            .unwrap();
        assert_eq!(new["structured"]["status"], "completed");
    })
    .await
    .unwrap();
    local.shutdown().await;
}

#[tokio::test]
async fn job_shutdown_on_monitor_or_listener_failure() {
    for monitor_failure in [true, false] {
        let local = Local::start();
        local
            .client
            .call("exec_command", json!({"command":TREE, "background":true}))
            .await
            .unwrap();
        let pids = group_pids(local.dir.path()).await;
        if monitor_failure {
            local.fail_monitor.store(true, Ordering::Relaxed);
        } else {
            // Closing the connector channel makes the next accept fail.
            drop(local.client);
        }
        let error = timeout(Duration::from_secs(2), local.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        if monitor_failure {
            assert!(matches!(error, WorkerError::Isolation));
        } else {
            assert!(matches!(error, WorkerError::Io(e) if e.kind() == io::ErrorKind::BrokenPipe));
        }
        group_gone(pids).await;
    }
}

#[tokio::test]
async fn job_shutdown_stops_running_group() {
    let local = Local::start();
    let r = local
        .client
        .call("exec_command", json!({"command":TREE,"background":true}))
        .await
        .unwrap();
    assert_eq!(r["structured"]["status"], "running");
    let pids = group_pids(local.dir.path()).await;
    local.shutdown().await;
    group_gone(pids).await;
}

#[tokio::test]
async fn job_tail_retention_gap_wrap_and_absolute_cursors() {
    const CAP: u64 = 8 * 1024 * 1024;
    const DROPPED: u64 = 9_000_000 - CAP;
    let f = Files::new();
    let r = f
        .run(
            "exec_command",
            json!({
                "command":"head -c 8999996 /dev/zero | LC_ALL=C tr '\\000' x; printf tail"
            }),
        )
        .await;
    let job = f.finished(&r["structured"]).await;
    assert_eq!(job["status"], "completed");
    assert_eq!(job["dropped_bytes"], DROPPED);
    assert!(job.get("gap").is_none());
    let id = &job["job_id"];
    let chunk = job["output"].as_str().unwrap();
    assert!(!chunk.is_empty() && chunk.bytes().all(|b| b == b'x'));
    assert_eq!(
        job["next_cursor"],
        (DROPPED + chunk.len() as u64).to_string()
    );
    let old = f.run("job_status", json!({"job_id":id,"cursor":"0"})).await;
    assert_eq!(old["structured"]["gap"], true);
    assert_eq!(old["structured"]["dropped_bytes"], DROPPED);
    assert_eq!(old["structured"]["output"], chunk);
    assert_eq!(old["structured"]["next_cursor"], job["next_cursor"]);
    let wrap = f
        .run("job_status", json!({"job_id":id,"cursor":CAP - 5}))
        .await;
    assert_eq!(wrap["structured"]["output"], chunk);
    let tail = f
        .run("job_status", json!({"job_id":id,"cursor":8999991}))
        .await;
    assert_eq!(tail["structured"]["output"], "xxxxxtail");
    assert_eq!(tail["structured"]["next_cursor"], "9000000");
    f.error(
        "job_status",
        json!({"job_id":id,"cursor":9000001}),
        "invalid_arguments",
    )
    .await;
}

#[tokio::test]
async fn job_utf8_chunks_and_lossy_decoding_use_source_offsets() {
    let f = Files::new();
    let source = "界🍏".repeat(800);
    f.put("stream", &source);
    let mut r = f
        .run(
            "exec_command",
            json!({"command":"cat stream","max_output_bytes":1024}),
        )
        .await;
    let mut assembled = String::new();
    loop {
        let data = &r["structured"];
        assert_eq!(data["status"], "completed");
        assert_eq!(data["exit_code"], 0);
        let chunk = data["output"].as_str().unwrap();
        assert!(!chunk.contains(char::REPLACEMENT_CHARACTER));
        assert!(r["text"].as_str().unwrap().ends_with(chunk));
        assembled.push_str(chunk);
        assert_eq!(data["next_cursor"], assembled.len().to_string());
        if chunk.is_empty() {
            break;
        }
        r = f.run("job_status", json!({"job_id":data["job_id"],"cursor":data["next_cursor"],"max_output_bytes":1024})).await;
    }
    assert_eq!(assembled, source);

    let mut invalid = vec![0xff; 500];
    invalid.extend_from_slice(b"end\xe2\x82");
    f.put("stream", invalid);
    let first = f
        .run(
            "exec_command",
            json!({"command":"cat stream","max_output_bytes":1024}),
        )
        .await;
    let data = &first["structured"];
    let chunk = data["output"].as_str().unwrap();
    assert_eq!(data["next_cursor"], chunk.chars().count().to_string());
    let rest = f
        .run(
            "job_status",
            json!({"job_id":data["job_id"],"cursor":data["next_cursor"]}),
        )
        .await;
    assert_eq!(rest["structured"]["next_cursor"], "505");
    assert_eq!(
        format!("{chunk}{}", rest["structured"]["output"].as_str().unwrap()),
        format!("{}end�", "�".repeat(500))
    );
}

#[tokio::test]
async fn file_argument_validation() {
    let f = Files::new();
    for (op, args) in [
        ("workspace_snapshot", json!({"path":3})),
        ("workspace_snapshot", json!({"unknown":true})),
        ("list_files", json!({"limit":0})),
        ("list_files", json!({"limit":1.5})),
        ("list_files", json!({"limit":1001})),
        ("list_files", json!({"glob":"["})),
        ("search_code", json!({"query":""})),
        ("search_code", json!({"query":"x","regex":"true"})),
        ("search_code", json!({"query":"x","context_lines":6})),
        ("read_files", json!({"files":[]})),
        ("read_files", json!({"files":vec![json!({"path":"x"});11]})),
        (
            "read_files",
            json!({"files":[{"path":"x"},{"path":"","end_line":3}]}),
        ),
        ("read_files", json!({"files":[{"path":"x","start_line":0}]})),
        (
            "read_files",
            json!({"files":[{"path":"x","end_line":null}]}),
        ),
        (
            "read_files",
            json!({"files":[{"path":"x","start_line":3,"end_line":2}]}),
        ),
        ("write_file", json!({"path":"x","content":"abc"})),
        (
            "write_file",
            json!({"path":"x","mode":"bad","content":"abc"}),
        ),
        (
            "write_file",
            json!({"path":"x","mode":"append","content":1}),
        ),
        ("edit_file", json!({"path":"x","edits":[]})),
        (
            "edit_file",
            json!({"path":"x","edits":vec![json!({"old_text":"a","new_text":""});51]}),
        ),
        (
            "edit_file",
            json!({"path":"x","edits":[{"old_text":"","new_text":"x"}]}),
        ),
    ] {
        f.error(op, args, "invalid_arguments").await;
    }
}

#[tokio::test]
async fn paths_links_special_files_and_no_host_path_disclosure() {
    use std::os::unix::fs::symlink;
    let f = Files::new();
    let root = f.dir.path();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret");
    fs::write(&secret, "secret").unwrap();
    symlink(&secret, root.join("link")).unwrap();
    symlink(outside.path(), root.join("escape")).unwrap();
    symlink(outside.path().join("missing"), root.join("dangling")).unwrap();
    f.put("nested/file", "safe");
    symlink("nested", root.join("alias")).unwrap();
    symlink("nested/file", root.join("local")).unwrap();
    for path in ["local", "alias/file"] {
        let r = f.run("read_files", json!({"files":[{"path":path}]})).await;
        assert_eq!(r["structured"]["files"][0]["content"], "safe");
        f.error(
            "write_file",
            json!({"path":path,"mode":"overwrite","content":"bad"}),
            "not_regular_file",
        )
        .await;
    }
    let fifo = std::ffi::CString::new(root.join("pipe").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: fifo is a valid NUL-terminated temporary path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    for path in [
        "../x",
        secret.to_str().unwrap(),
        "link",
        "escape/secret",
        "dangling",
        "pipe",
        "bad\0path",
    ] {
        let read = f.run("read_files", json!({"files":[{"path":path}]})).await;
        assert!(
            matches!(
                read["structured"]["files"][0]["error"].as_str(),
                Some("outside_workspace" | "not_regular_file")
            ),
            "{read}"
        );
        assert!(!read.to_string().contains(outside.path().to_str().unwrap()));
        for mode in ["append", "overwrite", "create"] {
            let result = f
                .client
                .call(
                    "write_file",
                    json!({"mode":mode,"path":path,"content":"bad"}),
                )
                .await
                .unwrap();
            assert!(
                matches!(
                    result["error"]["code"].as_str(),
                    Some("outside_workspace" | "not_regular_file")
                ),
                "{result}"
            );
        }
    }
    f.error(
        "edit_file",
        json!({"path":"local","edits":[{"old_text":"safe","new_text":"bad"}]}),
        "not_regular_file",
    )
    .await;
    f.error(
        "workspace_snapshot",
        json!({"path":"escape"}),
        "not_regular_file",
    )
    .await;
    f.error(
        "search_code",
        json!({"path":"link","query":"x"}),
        "not_regular_file",
    )
    .await;
    f.error("list_files", json!({"path":"../"}), "outside_workspace")
        .await;
    assert_eq!(
        f.run("list_files", json!({})).await["structured"]["entries"],
        json!(["nested/file"])
    );
    assert_eq!(fs::read_to_string(secret).unwrap(), "secret");
    assert_eq!(
        fs::read_to_string(root.join("nested/file")).unwrap(),
        "safe"
    );
}

#[tokio::test]
async fn traversal_globs_search_and_context() {
    let f = Files::new();
    for dir in [
        ".git",
        "node_modules",
        "target",
        ".venv",
        "__pycache__",
        "dist",
        "build",
    ] {
        f.put(&format!("src/{dir}/omit.rs"), "hit");
    }
    f.put("src/a.rs", "before\nhit.1\nhit.2\nafter\nend\n");
    f.put("src/b.RS", "hitX3");
    f.put("binary", b"hit\0");
    f.put("bad", b"hit\xff");
    f.put("huge", vec![b'x'; 2 * 1024 * 1024 + 1]);
    let list = f
        .run("list_files", json!({"glob":"**/*.rs","path":"src"}))
        .await;
    assert_eq!(
        list["structured"],
        json!({"entries":["src/a.rs"],"limit":200,"truncated":false})
    );
    let limited = f.run("list_files", json!({"limit":2})).await;
    assert_eq!(
        limited["structured"],
        json!({"entries":["bad","binary"],"limit":2,"truncated":true})
    );
    let search = f
        .run("search_code", json!({"query":"hit.","context_lines":1}))
        .await;
    assert_eq!(search["structured"]["files_scanned"], 2);
    assert_eq!(search["structured"]["files_skipped"], 3);
    assert_eq!(search["structured"]["matches"].as_array().unwrap().len(), 2);
    assert!(search["text"].as_str().unwrap().starts_with(
        "src/a.rs-1- before\nsrc/a.rs:2: hit.1\nsrc/a.rs:3: hit.2\nsrc/a.rs-4- after\n"
    ));
    let re = f
        .run(
            "search_code",
            json!({"path":"src/a.rs","regex":true,"query":"^hit.2$"}),
        )
        .await;
    assert_eq!(
        re["structured"]["matches"],
        json!([{"path":"src/a.rs","line":3,"text":"hit.2"}])
    );
    f.error(
        "search_code",
        json!({"query":"[","regex":true}),
        "invalid_regex",
    )
    .await;
    f.put("lines", "界\n".repeat(500));
    let bounded = f
        .run("search_code", json!({"query":"界","max_output_bytes":1024}))
        .await;
    assert_eq!(bounded["structured"]["truncated"], true);
    assert!(bounded["structured"]["matches"].as_array().unwrap().len() < 500);
}

#[tokio::test]
async fn ranges_hash_partial_failures_and_continuation() {
    let f = Files::new();
    f.put("abc", "abc");
    f.put("dir/text", "one\ntwo\nthree\n");
    f.put("bin", b"x\0y");
    let r=f.run("read_files",json!({"files":[{"path":"abc"},{"path":"bin"},{"path":"missing"},{"path":"dir"},{"path":"dir/text","start_line":2,"end_line":2}]})).await;
    let files = &r["structured"]["files"];
    assert_eq!(
        files[0]["hash"],
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(files[1]["error"], "binary_file");
    assert_eq!(files[2]["error"], "not_found");
    assert_eq!(files[3]["error"], "is_directory");
    assert_eq!(files[4]["content"], "two\n");
    assert!(
        r["text"]
            .as_str()
            .unwrap()
            .contains("== dir/text lines 2-2 hash sha256:")
    );
    assert!(r["text"].as_str().unwrap().contains("   2\ttwo\n"));
    f.put("many", "line\n".repeat(20000));
    let r = f
        .run(
            "read_files",
            json!({"files":[{"path":"many"},{"path":"abc"}],"max_output_bytes":1}),
        )
        .await;
    let files = &r["structured"]["files"];
    assert_eq!(files[0]["truncated"], true);
    assert_eq!(
        files[0]["next_line"],
        files[0]["end_line"].as_u64().unwrap() + 1
    );
    assert_eq!(files[1]["skipped"], true);
    f.put("long", format!("{}界\nlast\n", "a".repeat(8191)));
    let r = f
        .run(
            "read_files",
            json!({"files":[{"path":"long"}],"max_output_bytes":1024}),
        )
        .await;
    assert_eq!(r["structured"]["files"][0]["line_truncated"], true);
    assert!(
        r["text"]
            .as_str()
            .unwrap()
            .contains("remainder of line omitted")
    );
    assert!(r["text"].as_str().unwrap().ends_with("[truncated]"));
    let next = &r["structured"]["files"][0]["next_line"];
    assert_eq!(next, 2);
    let resumed = f
        .run(
            "read_files",
            json!({"files":[{"path":"long","start_line":next}],"max_output_bytes":1024}),
        )
        .await;
    let item = &resumed["structured"]["files"][0];
    assert_eq!(item["content"], "last\n");
    assert_eq!(item["truncated"], false);
    assert!(item.get("next_line").is_none());

    // Leave too little room even for the second file's header.
    f.put("first", "x".repeat(830));
    let result = f.run("read_files", json!({"files":[{"path":"first"},{"path":"dir/text","start_line":2}],"max_output_bytes":1024})).await;
    let second = &result["structured"]["files"][1];
    assert_eq!(second["line_truncated"], true);
    assert_eq!(second["content"], "");
    assert_eq!(second["next_line"], 3);
    assert!(
        result["text"]
            .as_str()
            .unwrap()
            .contains("remainder of line omitted")
    );
}

#[tokio::test]
async fn oversized_reads_are_per_file_and_edits_leave_the_file_alone() {
    let f = Files::new();
    let file = fs::File::create(f.dir.path().join("large")).unwrap();
    file.set_len(33 * 1024 * 1024).unwrap();
    f.put("small", "ok");
    let result = f
        .run(
            "read_files",
            json!({"files":[{"path":"large","end_line":1},{"path":"small"}]}),
        )
        .await;
    let files = &result["structured"]["files"];
    assert_eq!(files[0]["error"], "too_large");
    assert!(files[0].get("hash").is_none());
    assert_eq!(files[1]["content"], "ok");
    f.error(
        "edit_file",
        json!({"path":"large","edits":[{"old_text":"x","new_text":"y"}]}),
        "too_large",
    )
    .await;
    assert_eq!(file.metadata().unwrap().len(), 33 * 1024 * 1024);
}

#[tokio::test]
async fn write_modes_hash_and_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let f = Files::new();
    let file = f.dir.path().join("file");
    let write = |mode: &str, content: &str| json!({"path":"file","content":content,"mode":mode});
    f.run("write_file", write("create", "a")).await;
    f.error("write_file", write("create", "b"), "already_exists")
        .await;
    let append = f.run("write_file", write("append", "bc")).await;
    assert_eq!(append["structured"]["bytes_written"], 2);
    assert_eq!(
        append["structured"]["hash"],
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "abc");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    f.run("write_file", write("overwrite", "")).await;
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o750);
    assert_eq!(fs::read(&file).unwrap(), b"");
    fs::remove_file(&file).unwrap();
    f.run("write_file", write("append", "x")).await;
    assert_eq!(fs::read(&file).unwrap(), b"x");
    fs::remove_file(&file).unwrap();
    f.run("write_file", write("overwrite", "a")).await;
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o644);
    f.error(
        "write_file",
        json!({"mode":"create","path":"missing/path","content":""}),
        "not_found",
    )
    .await;
    f.error(
        "write_file",
        json!({"mode":"append","path":".","content":""}),
        "is_directory",
    )
    .await;
}

#[tokio::test]
async fn atomic_edits_validate_original_and_return_context_hunks() {
    let f = Files::new();
    let before = "aaa\none\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
    f.put("file", before);
    let edit = |old: &str, new: &str| json!({"old_text":old,"new_text":new});
    for (edits, code) in [
        (vec![edit("one", "x"), edit("absent", "")], "no_match"),
        (vec![edit("aa", "")], "ambiguous_match"),
        (vec![edit("one", ""), edit("ne\ntwo", "x")], "overlap"),
    ] {
        f.error("edit_file", json!({"path":"file","edits":edits}), code)
            .await;
    }
    let mut args = json!({"path":"file","edits":[edit("ten","done"),edit("one","ten\nextra")],"expected_hash":"old"});
    f.error("edit_file", args.clone(), "conflict").await;
    assert_eq!(
        fs::read_to_string(f.dir.path().join("file")).unwrap(),
        before
    );
    let read = f
        .run("read_files", json!({"files":[{"path":"file"}]}))
        .await;
    args["expected_hash"] = read["structured"]["files"][0]["hash"].clone();
    let result = f.run("edit_file", args.clone()).await;
    assert_eq!(result["structured"]["previous_hash"], args["expected_hash"]);
    assert_eq!(result["structured"]["changes"], 2);
    assert_eq!(result["structured"]["diff_truncated"], false);
    let diff = result["text"].as_str().unwrap();
    assert!(
        diff.contains("@@ -1,5 +1,6 @@\n aaa\n-one\n+ten\n+extra\n two\n three\n four\n"),
        "{diff}"
    );
    assert!(
        diff.contains("@@ -8,4 +9,4 @@\n seven\n eight\n nine\n-ten\n+done\n"),
        "{diff}"
    );
    let actual = fs::read_to_string(f.dir.path().join("file")).unwrap();
    assert!(actual.starts_with("aaa\nten\nextra\n") && actual.ends_with("done\n"));
    let truncated=f.run("edit_file",json!({"path":"file","edits":[edit("done",&"界".repeat(100_000))],"max_output_bytes":1024})).await;
    assert_eq!(truncated["structured"]["diff_truncated"], true);
    assert!(truncated["text"].as_str().unwrap().len() <= 1024);
    assert!(truncated["text"].as_str().unwrap().contains("[truncated:"));
    assert!(fs::metadata(f.dir.path().join("file")).unwrap().len() >= 300_000);
}

#[tokio::test]
async fn snapshot_rejects_external_git_directory_and_gitfile() {
    let f = Files::new();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(outside.path().join("refs/heads")).unwrap();
    fs::create_dir(outside.path().join("objects")).unwrap();
    fs::write(outside.path().join("HEAD"), "ref: refs/heads/outside\n").unwrap();
    let git = f.dir.path().join(".git");
    std::os::unix::fs::symlink(outside.path(), &git).unwrap();
    for link in [true, false] {
        if !link {
            fs::remove_file(&git).unwrap();
            fs::write(&git, format!("gitdir: {}\n", outside.path().display())).unwrap();
        }
        let result = f.run("workspace_snapshot", json!({})).await;
        assert!(result["structured"].get("git").is_none());
        assert!(
            result["text"]
                .as_str()
                .unwrap()
                .contains("git: unavailable")
        );
        assert!(!result.to_string().contains("outside"));
    }
}

#[tokio::test]
async fn snapshot_is_metadata_only_and_git_is_optional() {
    let f = Files::new();
    f.put("README.md", "private");
    f.put("Cargo.toml", "private");
    f.put("src/a", "private");
    f.put("target/b", "private");
    f.put(".git/invalid", "private");
    let r = f.run("workspace_snapshot", json!({})).await;
    assert_eq!(
        r["structured"]["structure"],
        json!(["Cargo.toml", "README.md", "src/"])
    );
    assert_eq!(
        r["structured"]["key_files"][1],
        json!({"path":"README.md","size":7})
    );
    assert!(r["structured"]["versions"].is_object());
    assert!(r["text"].as_str().unwrap().contains("git: unavailable"));
    assert!(!r.to_string().contains("private"));
    // Minimal empty repository fixture. No Git mutation or project scripts.
    f.put(".git/HEAD", "ref: refs/heads/fixture\n");
    f.put(".git/config", "[core]\nrepositoryformatversion = 0\n");
    fs::create_dir_all(f.dir.path().join(".git/refs/heads")).unwrap();
    fs::create_dir_all(f.dir.path().join(".git/objects")).unwrap();
    let r = f.run("workspace_snapshot", json!({})).await;
    if r["structured"]["versions"].get("git").is_some() {
        assert!(
            r["structured"]["git"][0]
                .as_str()
                .unwrap()
                .contains("fixture"),
            "{r}"
        );
        assert!(!f.dir.path().join(".git/index").exists());
    }
    for i in 0..110 {
        f.put(&format!("src/f{i}"), "");
    }
    let r = f.run("workspace_snapshot", json!({"path":"src"})).await;
    assert_eq!(r["structured"]["structure"].as_array().unwrap().len(), 100);
    assert_eq!(r["structured"]["truncated"], true);
}
