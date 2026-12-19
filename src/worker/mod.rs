pub mod isolation;

use std::{
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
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
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);

fn dispatch(request: Request, isolated: bool) -> Response {
    if !isolated {
        return Response::failure(Some(request.id), ErrorCode::Unavailable);
    }
    let result = match request.op.as_str() {
        "ping" => json!({"text":"pong", "version":VERSION, "isolated":isolated}),
        "info" => {
            json!({"version":VERSION, "isolated":isolated, "workspace":"/workspace", "cache":"/cache"})
        }
        _ => return Response::failure(Some(request.id), ErrorCode::UnknownOp),
    };
    Response::success(request.id, result)
}

pub(crate) async fn handle(
    mut stream: UnixStream,
    isolated: &AtomicBool,
) -> Result<(), ProtocolError> {
    let request = protocol::read_frame(&mut stream, MAX_FRAME_BYTES)
        .await
        .and_then(|bytes| protocol::decode_request(&bytes));
    let response = match request {
        Ok(request) => dispatch(request, isolated.load(Ordering::Acquire)),
        Err(error) => error.into_response(),
    };
    let bytes = serde_json::to_vec(&response).map_err(|_| ProtocolError::Invalid {
        code: ErrorCode::Internal,
        id: response.id,
    })?;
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
    let targets = Arc::new(cfg.forbidden_targets);
    serve(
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
    accept: impl Fn() -> A,
    check: impl Fn() -> C + Send + 'static,
    period: Duration,
    shutdown: impl Future<Output = io::Result<()>>,
    ready: impl FnOnce(),
) -> Result<(), WorkerError> {
    tokio::pin!(shutdown);
    let report = tokio::select! {
        result = &mut shutdown => return Ok(result?),
        report = check() => report,
    };
    if !report.is_isolated() {
        error!(reachable = %report.targets(), "worker isolation check failed");
        return Err(WorkerError::Isolation);
    }
    ready();
    let isolated = Arc::new(AtomicBool::new(true));
    // Dropping this set also cancels the monitor on listener failure or shutdown.
    let mut monitor = JoinSet::new();
    let state = isolated.clone();
    monitor.spawn(async move { isolation::monitor(&state, period, check).await });
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            signal = &mut shutdown => { signal?; break; }
            _ = monitor.join_next() => return Err(WorkerError::Isolation),
            Some(_) = tasks.join_next(), if !tasks.is_empty() => (),
            stream = accept() => {
                let stream = stream?;
                if tasks.len() == MAX_CONNECTIONS {
                    drop(stream);
                    continue;
                }
                let isolated = isolated.clone();
                tasks.spawn(async move {
                    match timeout(REQUEST_DEADLINE, handle(stream, &isolated)).await {
                        Err(_) => warn!("worker request timed out"),
                        Ok(Err(_)) => warn!("worker response write failed"),
                        Ok(Ok(())) => (),
                    }
                });
            }
        }
    }
    while !tasks.is_empty() {
        tokio::select! {
            _ = monitor.join_next() => return Err(WorkerError::Isolation),
            _ = tasks.join_next() => (),
        }
    }
    Ok(())
}
