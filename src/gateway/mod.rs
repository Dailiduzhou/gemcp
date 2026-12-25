mod auth;
pub mod health;
mod rate_limit;
pub mod tools;
pub mod worker;

use std::{io, sync::Arc, time::Duration};

use actix_web::{
    App, Error, HttpResponse, HttpServer,
    dev::{ServiceFactory, ServiceRequest, ServiceResponse},
    guard,
    middleware::{Next, from_fn},
    web,
};
use rmcp_actix_web::transport::{LocalSessionManager, StreamableHttpService};
use tracing::info;
use tracing_subscriber::{EnvFilter, Layer, filter::filter_fn, fmt, prelude::*};

use crate::{
    config::ServeConfig,
    error::{ConfigError, GatewayError},
    key::KeyStore,
};
use rate_limit::RateLimiter;
use tools::GemcpService;
use worker::WorkerClient;

fn not_found() -> HttpResponse {
    HttpResponse::NotFound().json(serde_json::json!({"error":"not_found"}))
}

// Actix's request timeout only covers headers. Bound body receipt and MCP dispatch too.
async fn request_timeout(
    req: ServiceRequest,
    next: Next<actix_web::body::BoxBody>,
) -> Result<ServiceResponse, Error> {
    // Keep the worker deadline inside the HTTP deadline so MCP can return a tool error.
    let budget = req.app_data::<Duration>().copied().unwrap_or_default();
    tokio::time::timeout(Duration::from_secs(10) + budget, next.call(req))
        .await
        .map_err(|_| actix_web::error::ErrorRequestTimeout("request timed out"))?
}

pub fn build_app(
    cfg: &ServeConfig,
    key_store: Arc<KeyStore>,
) -> App<
    impl ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse,
        Error = Error,
        InitError = (),
    > + use<>,
> {
    AppFactory::new(cfg, key_store).build()
}

#[derive(Clone)]
pub struct AppFactory {
    worker: Option<Arc<WorkerClient>>,
    keys: web::Data<KeyStore>,
    limiter: web::Data<RateLimiter>,
    http_service: StreamableHttpService<GemcpService>,
    limit: usize,
}

impl AppFactory {
    pub fn new(cfg: &ServeConfig, key_store: Arc<KeyStore>) -> Self {
        let worker = cfg.worker_socket.as_ref().map(|path| {
            Arc::new(WorkerClient::new(
                path.clone(),
                Duration::from_secs(cfg.worker_timeout_secs),
            ))
        });
        Self::with_worker(cfg, key_store, worker)
    }

    pub(crate) fn with_worker(
        cfg: &ServeConfig,
        key_store: Arc<KeyStore>,
        worker: Option<Arc<WorkerClient>>,
    ) -> Self {
        let limit = cfg.max_body_bytes;
        let output_limit = cfg.max_output_bytes;
        let client = worker.clone();
        let limiter = web::Data::new(RateLimiter::new(cfg.rate_limit_per_minute));
        let http_service = StreamableHttpService::builder()
            .service_factory(Arc::new(move || {
                Ok(GemcpService::new(client.clone(), output_limit))
            }))
            .session_manager(Arc::new(LocalSessionManager::default()))
            .stateful_mode(false)
            .json_response(true)
            .max_request_body_bytes(limit)
            .allowed_hosts(vec![cfg.domain.as_str().to_owned()])
            .build();

        Self {
            worker,
            keys: web::Data::from(key_store),
            limiter,
            http_service,
            limit,
        }
    }

    pub fn build(
        &self,
    ) -> App<
        impl ServiceFactory<
            ServiceRequest,
            Config = (),
            Response = ServiceResponse,
            Error = Error,
            InitError = (),
        > + use<>,
    > {
        App::new()
            .app_data(self.worker.as_ref().map(|w| w.timeout).unwrap_or_default())
            .app_data(self.keys.clone())
            .app_data(self.limiter.clone())
            .app_data(web::PayloadConfig::default().limit(self.limit))
            .wrap(from_fn(auth::key_auth))
            // Actix executes the last wrapper first, including for rejected keys.
            .wrap(from_fn(rate_limit::rate_limit))
            .service(
                self.http_service
                    .clone()
                    .scope_with_path("/mcp/{key}")
                    .wrap(from_fn(request_timeout))
                    // Actix can decode an escaped prefix that raw-path auth did not see.
                    .guard(guard::fn_guard(|ctx| {
                        ctx.head().uri.path().starts_with("/mcp/")
                    })),
            )
            .service(
                web::resource("/healthz")
                    .guard(guard::Get())
                    .guard(guard::fn_guard(|ctx| ctx.head().uri.path() == "/healthz"))
                    .to(health::healthz),
            )
            .default_service(web::to(|| async { not_found() }))
    }
}

pub fn init_logging(filter: EnvFilter) {
    subscriber(filter, io::stderr).init();
}

pub fn log_subscriber<W: for<'a> fmt::MakeWriter<'a> + Send + Sync + 'static>(
    level: &str,
    writer: W,
) -> Result<impl tracing::Subscriber + Send + Sync + use<W>, ConfigError> {
    let filter = EnvFilter::try_new(level).map_err(|_| ConfigError {
        variable: "GEMCP_LOG_LEVEL",
        expected: "a valid EnvFilter directive",
    })?;
    Ok(subscriber(filter, writer))
}

fn subscriber<W: for<'a> fmt::MakeWriter<'a> + Send + Sync + 'static>(
    filter: EnvFilter,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync {
    // Dependency diagnostics can include raw headers, URIs and RPC bodies.
    let project_only = filter_fn(|metadata| {
        metadata
            .target()
            .starts_with(concat!(env!("CARGO_CRATE_NAME"), "::"))
    });
    tracing_subscriber::registry().with(filter).with(
        fmt::layer()
            .with_ansi(false)
            .with_writer(writer)
            .with_filter(project_only),
    )
}

pub(crate) async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

pub async fn run(cfg: ServeConfig) -> Result<(), GatewayError> {
    let keys = Arc::new(KeyStore::ensure(&cfg.key_dir)?);
    let factory = AppFactory::new(&cfg, keys);
    let mut server = HttpServer::new(move || factory.build()).disable_signals();
    if let Some(workers) = cfg.workers {
        server = server.workers(workers.get());
    }
    let mut server = server.bind((cfg.bind, cfg.port))?.run();
    info!(
        "gemcp listening on {}:{} with key file {}",
        cfg.bind,
        cfg.port,
        cfg.key_dir.join("test-key").display()
    );
    tokio::select! {
        result = &mut server => result?,
        signal = shutdown_signal() => {
            let handle = server.handle();
            let ((), result) = tokio::join!(handle.stop(true), server);
            result?;
            signal?;
        }
    }
    Ok(())
}
