use std::{
    io,
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{net::TcpStream, task::JoinSet, time};
use tracing::{error, info};

#[derive(Debug)]
pub struct IsolationReport {
    pub reachable: Vec<SocketAddr>,
}

impl IsolationReport {
    pub fn is_isolated(&self) -> bool {
        self.reachable.is_empty()
    }

    pub fn targets(&self) -> String {
        self.reachable
            .iter()
            .map(SocketAddr::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub async fn check(targets: &[SocketAddr]) -> IsolationReport {
    check_with(targets, TcpStream::connect).await
}

pub(crate) async fn check_with<T, F>(
    targets: &[SocketAddr],
    connect: impl Fn(SocketAddr) -> F,
) -> IsolationReport
where
    F: Future<Output = io::Result<T>> + Send + 'static,
{
    let mut probes = JoinSet::new();
    for &addr in targets {
        let attempt = connect(addr);
        probes.spawn(async move {
            matches!(
                time::timeout(Duration::from_secs(2), attempt).await,
                Ok(Ok(_))
            )
            .then_some(addr)
        });
    }
    let mut reachable = Vec::new();
    while let Some(result) = probes.join_next().await {
        if let Some(addr) = result.expect("isolation probe task failed") {
            reachable.push(addr);
        }
    }
    reachable.sort_unstable();
    IsolationReport { reachable }
}

pub(super) async fn monitor<C: Future<Output = IsolationReport>>(
    isolated: &AtomicBool,
    period: Duration,
    check: impl Fn() -> C,
    transition: impl Fn(bool),
) {
    let mut timer = time::interval_at(time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let report = check().await;
        let now = report.is_isolated();
        if isolated.load(Ordering::Acquire) != now {
            // Close dispatch first on failure and reopen it last on recovery.
            if now {
                transition(true);
                isolated.store(true, Ordering::Release);
                info!("worker isolation restored");
            } else {
                isolated.store(false, Ordering::Release);
                transition(false);
                error!(reachable = %report.targets(), "worker quarantined: isolation check failed");
            }
        }
    }
}
