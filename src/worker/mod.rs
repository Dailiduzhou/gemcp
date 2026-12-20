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
    config::Config,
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
    pub(crate) fn new(cfg: &Config) -> Arc<Self> {
        Arc::new(Self {
            isolated: AtomicBool::new(true),
            workspace_dir: cfg.workspace_dir.clone(),
            cache_dir: cfg.cache_dir.clone(),
            workspace: workspace::Workspace::new(&cfg.workspace_dir).ok(),
            max_output_bytes: cfg.max_output_bytes,
            writes: Arc::default(),
            file_slots: Arc::new(tokio::sync::Semaphore::new(4)),
            jobs: jobs::JobManager::new(cfg),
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
    let mut response = match request {
        Ok(request) => dispatch(request, state).await,
        Err(error) => error.into_response(),
    };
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
        response = Response::failure(response.id, ErrorCode::TooLarge);
        bytes = encode(&response)?;
    }
    protocol::write_frame(&mut stream, &bytes).await?;
    stream.shutdown().await?;
    Ok(())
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

fn bind(path: &Path) -> Result<(UnixListener, BoundSocket<'_>), WorkerError> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(path)?,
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
        warn!(%error, "could not set worker socket mode to 0660");
    }
    Ok((listener, socket))
}

pub async fn run(cfg: Config) -> Result<(), WorkerError> {
    let path = cfg.worker_socket.as_deref().ok_or(WorkerError::NotSocket)?;
    if cfg.forbidden_targets.is_empty() {
        return Err(WorkerError::Isolation);
    }
    let (listener, socket) = bind(path)?;
    let state = WorkerState::new(&cfg);
    let targets = Arc::new(cfg.forbidden_targets);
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
            Some(_) = tasks.join_next(), if !tasks.is_empty() => (),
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
            _ = tasks.join_next() => (),
        }
    }
    Ok(())
}
