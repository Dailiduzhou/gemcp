mod files;
pub mod isolation;
mod jobs;
mod tool;
mod webfetch;
mod workspace;

use std::{
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::json;
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    task::JoinSet,
    time::timeout,
};
use tracing::{error, info, warn};

pub use crate::error::WorkerError;
use crate::{
    config::WorkerConfig,
    gateway::shutdown_signal,
    protocol::{
        self, ErrorCode, MAX_CONNECTIONS, MAX_FRAME_BYTES, ProtocolError, Request, Response,
    },
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REQUEST_DEADLINE: Duration = Duration::from_secs(25);

pub(crate) struct WorkerState {
    pub(crate) isolated: AtomicBool,
    workspace_dir: PathBuf,
    cache_dir: PathBuf,
    workspace: Option<workspace::Workspace>,
    max_output_bytes: usize,
    writes: Arc<tokio::sync::Mutex<()>>,
    file_slots: Arc<tokio::sync::Semaphore>,
    jobs: Arc<jobs::JobManager>,
    #[cfg(test)]
    pub(crate) web_fixture: Option<(PathBuf, std::net::IpAddr)>,
}

impl WorkerState {
    pub(crate) fn new(cfg: &WorkerConfig) -> Arc<Self> {
        Arc::new(Self {
            isolated: AtomicBool::new(true),
            workspace_dir: cfg.workspace_dir.clone(),
            cache_dir: cfg.cache_dir.clone(),
            workspace: workspace::Workspace::new(&cfg.workspace_dir).ok(),
            max_output_bytes: cfg.max_output_bytes,
            writes: Arc::default(),
            file_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            jobs: jobs::JobManager::new(&cfg.jobs),
            #[cfg(test)]
            web_fixture: None,
        })
    }
}

async fn dispatch(request: Request, state: Arc<WorkerState>) -> Response {
    let isolated = state.isolated.load(Ordering::Acquire);
    if !isolated {
        return Response::failure(Some(request.id), ErrorCode::Unavailable);
    }
    let result = match request.op.as_str() {
        "ping" => json!({"text":"pong", "version":VERSION, "isolated":isolated}),
        "info" => {
            json!({"version":VERSION, "isolated":isolated, "workspace":state.workspace_dir.to_string_lossy(), "cache":state.cache_dir.to_string_lossy()})
        }
        "workspace_snapshot" | "list_files" | "search_code" | "read_files" | "write_file"
        | "edit_file" => files::execute(state, request.op, request.args).await,
        "web_fetch" => webfetch::execute(&state, request.args)
            .await
            .unwrap_or_else(tool::Error::response),
        "exec_command" | "job_status" | "job_cancel" => state
            .jobs
            .execute(
                state.workspace.as_ref(),
                &request.op,
                request.args,
                state.max_output_bytes,
            )
            .await
            .unwrap_or_else(tool::Error::response),
        _ => return Response::failure(Some(request.id), ErrorCode::UnknownOp),
    };
    Response::success(request.id, result)
}

pub(crate) async fn handle(
    mut stream: UnixStream,
    state: Arc<WorkerState>,
) -> Result<(), ProtocolError> {
    let request = protocol::read_frame(&mut stream, MAX_FRAME_BYTES)
        .await
        .and_then(|bytes| protocol::decode_request(&bytes));
    let response = match request {
        Ok(request) => dispatch(request, state).await,
        Err(error) => error.into_response(),
    };
    write_response(&mut stream, response).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn write_response(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    response: Response,
) -> Result<(), ProtocolError> {
    let encode = |response: &Response| {
        serde_json::to_vec(response).map_err(|_| ProtocolError::Invalid {
            code: ErrorCode::Internal,
            id: response.id.clone(),
        })
    };
    let mut bytes = encode(&response)?;
    // Text and structured output can both contain the same control bytes,
    // each expanding to six bytes in JSON. Never send a partial result.
    if bytes.len() > MAX_FRAME_BYTES {
        bytes = encode(&Response::failure(response.id, ErrorCode::TooLarge))?;
        if bytes.len() > MAX_FRAME_BYTES {
            bytes = encode(&Response::failure(None, ErrorCode::TooLarge))?;
        }
    }
    protocol::write_frame(stream, &bytes).await
}

// Only unlink the socket we created, even if a replacement worker has started.
struct BoundSocket<'a> {
    path: &'a Path,
    meta: fs::Metadata,
}

impl Drop for BoundSocket<'_> {
    fn drop(&mut self) {
        if let Ok(meta) = fs::symlink_metadata(self.path)
            && meta.ino() == self.meta.ino()
            && meta.dev() == self.meta.dev()
            && let Err(error) = fs::remove_file(self.path)
        {
            warn!(%error, "could not remove worker socket");
        }
    }
}

fn stale_socket(probe: io::Result<()>) -> io::Result<bool> {
    use io::ErrorKind::*;
    match probe {
        Err(e) if e.kind() == ConnectionRefused => Ok(true),
        Err(e) if e.kind() == NotFound => Ok(false),
        Err(e) if !matches!(e.kind(), WouldBlock | PermissionDenied) => Err(e),
        _ => Err(io::Error::new(AddrInUse, "worker socket is already in use")),
    }
}

fn private_parent(path: &Path) -> io::Result<bool> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(fs::metadata(dir)?.mode() & 0o077 == 0)
}

fn bind(path: &Path) -> Result<(UnixListener, BoundSocket<'_>), WorkerError> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            let probe = std::os::unix::net::UnixStream::connect(path).map(drop);
            if stale_socket(probe)? {
                let current = fs::symlink_metadata(path)?;
                if current.ino() != meta.ino() || current.dev() != meta.dev() {
                    return Err(io::Error::from(io::ErrorKind::AddrInUse).into());
                }
                fs::remove_file(path)?;
            }
        }
        Ok(_) => return Err(WorkerError::NotSocket),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(path)?;
    let socket = BoundSocket {
        path,
        meta: fs::symlink_metadata(path)?,
    };
    // Some file sharing layers reject chmod on sockets; the 0700 directory already
    // restricts access to the owner, so a failed chmod is not fatal.
    if let Err(error) = fs::set_permissions(path, Permissions::from_mode(0o660)) {
        if !private_parent(path)? {
            return Err(error.into());
        }
        warn!(%error, "could not set worker socket mode to 0660");
    }
    Ok((listener, socket))
}

pub async fn run(cfg: WorkerConfig) -> Result<(), WorkerError> {
    let path = &cfg.worker_socket;
    let (listener, socket) = bind(path)?;
    let state = WorkerState::new(&cfg);
    let targets = Arc::new(cfg.forbidden_targets.into_vec());
    serve(
        state,
        || async { listener.accept().await.map(|(stream, _)| stream) },
        move || {
            let targets = targets.clone();
            async move { isolation::check(&targets).await }
        },
        Duration::from_secs(cfg.isolation_check_secs),
        shutdown_signal(),
        || {
            info!(
                uid = socket.meta.uid(),
                version = VERSION,
                "worker listening on {}",
                path.display()
            )
        },
    )
    .await
}

fn check_request_task(joined: Result<(), tokio::task::JoinError>) {
    if let Err(err) = joined
        && !err.is_cancelled()
    {
        warn!("worker request task failed");
    }
}

pub(crate) async fn serve<
    A: Future<Output = io::Result<UnixStream>>,
    C: Future<Output = isolation::IsolationReport> + Send + 'static,
>(
    state: Arc<WorkerState>,
    accept: impl Fn() -> A,
    check: impl Fn() -> C + Send + 'static,
    period: Duration,
    shutdown: impl Future<Output = io::Result<()>>,
    ready: impl FnOnce(),
) -> Result<(), WorkerError> {
    tokio::pin!(shutdown);
    let report = tokio::select! {
        result = &mut shutdown => {
            state.jobs.shutdown().await;
            return result.map_err(WorkerError::Io);
        },
        report = check() => report,
    };
    if !report.is_isolated() {
        error!(reachable = %report.targets(), "worker isolation check failed");
        state.jobs.shutdown().await;
        return Err(WorkerError::Isolation);
    }
    ready();
    // Dropping this set also cancels the monitor on listener failure or shutdown.
    let mut monitor = JoinSet::new();
    let monitored = state.clone();
    monitor.spawn(async move {
        isolation::monitor(&monitored.isolated, period, check, |isolated| {
            if isolated {
                monitored.jobs.recover();
            } else {
                monitored.jobs.quarantine();
            }
        })
        .await
    });
    let mut cleanup = tokio::time::interval(Duration::from_secs(30));
    let mut tasks = JoinSet::new();
    let result = loop {
        tokio::select! {
            biased;
            signal = &mut shutdown => break signal.map_err(WorkerError::Io),
            _ = monitor.join_next() => break Err(WorkerError::Isolation),
            _ = cleanup.tick() => state.jobs.cleanup(),
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => check_request_task(joined),
            stream = accept() => {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(error) => break Err(error.into()),
                };
                if tasks.len() == MAX_CONNECTIONS {
                    drop(stream);
                    continue;
                }
                let state = state.clone();
                tasks.spawn(async move {
                    match timeout(REQUEST_DEADLINE, handle(stream, state)).await {
                        Err(_) => warn!("worker request timed out"),
                        Ok(Err(_)) => warn!("worker response write failed"),
                        Ok(Ok(())) => (),
                    }
                });
            }
        }
    };
    state.jobs.shutdown().await;
    result?;
    while !tasks.is_empty() {
        tokio::select! {
            _ = monitor.join_next() => return Err(WorkerError::Isolation),
            Some(joined) = tasks.join_next() => check_request_task(joined),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn all_tool_families_reject_invalid_output_budgets() {
        let cfg = WorkerConfig::from_vars(|key| {
            (key == "GEMCP_FORBIDDEN_TARGETS").then(|| "127.0.0.1:1".into())
        })
        .unwrap();
        let state = WorkerState::new(&cfg.config);
        for (op, args) in [
            ("list_files", json!({"path":"."})),
            ("job_status", json!({"job_id":"missing"})),
            ("web_fetch", json!({"url":"invalid"})),
        ] {
            for value in [
                serde_json::Value::Null,
                json!(-1),
                json!(1.5),
                json!("42"),
                json!(false),
            ] {
                let mut args = args.clone();
                args["max_output_bytes"] = value;
                let request = Request {
                    v: protocol::VERSION,
                    id: "test".into(),
                    op: op.into(),
                    args,
                };
                assert_eq!(
                    dispatch(request, state.clone()).await.result.unwrap(),
                    tool::Error::InvalidArguments.response(),
                    "{op}"
                );
            }
        }
    }

    #[tokio::test]
    async fn oversized_error_id_falls_back_to_null() {
        for len in [65, MAX_FRAME_BYTES - 16] {
            let id = "x".repeat(len);
            let request = serde_json::to_vec(&json!({"id":id})).unwrap();
            assert!(request.len() <= MAX_FRAME_BYTES);
            let error = protocol::decode_request(&request).unwrap_err();
            let mut wire = Vec::new();
            write_response(&mut wire, error.into_response())
                .await
                .unwrap();
            let frame = protocol::read_frame(&mut wire.as_slice(), MAX_FRAME_BYTES)
                .await
                .unwrap();
            let reply = protocol::decode_response(&frame).unwrap();
            if len == 65 {
                assert_eq!(reply.id, Some(id));
                assert_eq!(reply.error.unwrap().code, ErrorCode::BadRequest);
            } else {
                assert_eq!(reply.id, None);
                assert_eq!(reply.error.unwrap().code, ErrorCode::TooLarge);
            }
        }
    }

    #[test]
    fn only_refused_connections_allow_unlink() {
        use io::ErrorKind::*;
        for probe in [Ok(()), Err(WouldBlock.into()), Err(PermissionDenied.into())] {
            assert_eq!(stale_socket(probe).unwrap_err().kind(), AddrInUse);
        }
        assert!(stale_socket(Err(ConnectionRefused.into())).unwrap());
        assert!(!stale_socket(Err(NotFound.into())).unwrap());
        assert_eq!(
            stale_socket(Err(TimedOut.into())).unwrap_err().kind(),
            TimedOut
        );
    }

    #[tokio::test]
    async fn bind_protects_active_and_replaces_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w");
        let listener = match UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                use io::Write;
                let _ = writeln!(
                    io::stderr().lock(),
                    "Unix bind denied ({e}), socket replacement unverified"
                );
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let _initial = match UnixStream::connect(&path).await {
            Ok(stream) => stream,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                use io::Write;
                let _ = writeln!(
                    io::stderr().lock(),
                    "Unix connect denied ({e}), socket replacement unverified"
                );
                return;
            }
            Err(e) => panic!("{e}"),
        };
        let _ = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("initial accept timed out")
            .unwrap();
        assert!(
            matches!(bind(&path), Err(WorkerError::Io(e)) if e.kind() == io::ErrorKind::AddrInUse)
        );
        let _probe = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("probe accept timed out")
            .unwrap();
        let _client = UnixStream::connect(&path).await.unwrap();
        let _peer = timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("client accept timed out")
            .unwrap();
        drop(listener);
        // Parallel tests using Command::pre_exec can briefly hold the inherited
        // listener fd between fork() and exec() before O_CLOEXEC closes it.
        timeout(Duration::from_secs(2), async {
            while !matches!(
                std::os::unix::net::UnixStream::connect(&path),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused
            ) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("dropped listener socket never became stale");
        let (_new, _guard) = bind(&path).unwrap();
        UnixStream::connect(&path).await.unwrap();
    }

    #[test]
    fn bind_preserves_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w");
        fs::write(&path, "keep").unwrap();
        assert!(matches!(bind(&path), Err(WorkerError::NotSocket)));
        assert_eq!(fs::read_to_string(path).unwrap(), "keep");
    }

    #[test]
    fn chmod_fallback_requires_private_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w");
        for (mode, private) in [(0o700, true), (0o750, false), (0o701, false)] {
            fs::set_permissions(dir.path(), Permissions::from_mode(mode)).unwrap();
            assert_eq!(private_parent(&path).unwrap(), private);
        }
    }
}
