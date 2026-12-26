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
    pub probe_failed: bool,
    pub reachable: Vec<SocketAddr>,
}

impl IsolationReport {
    pub fn is_isolated(&self) -> bool {
        self.reachable.is_empty() && !self.probe_failed
    }

    pub fn targets(&self) -> String {
        self.reachable
            .iter()
            .map(SocketAddr::to_string)
            .chain(self.probe_failed.then(|| "probe failed".to_owned()))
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
            match time::timeout(Duration::from_secs(2), attempt).await {
                Ok(Ok(_)) => Ok(Some(addr)),
                Err(_) => Ok(None),
                Ok(Err(error)) if network_blocked(&error) => Ok(None),
                Ok(Err(_)) => Err(()),
            }
        });
    }
    let mut reachable = Vec::new();
    let mut probe_failed = false;
    while let Some(result) = probes.join_next().await {
        match result {
            Ok(Ok(Some(addr))) => reachable.push(addr),
            Ok(Ok(None)) => (),
            Ok(Err(())) | Err(_) => probe_failed = true,
        }
    }
    reachable.sort_unstable();
    IsolationReport {
        reachable,
        probe_failed,
    }
}

fn network_blocked(error: &io::Error) -> bool {
    use io::ErrorKind::*;
    matches!(
        error.kind(),
        ConnectionRefused
            | NetworkUnreachable
            | HostUnreachable
            | TimedOut
            | PermissionDenied
            | AddrNotAvailable
            | ConnectionReset
    ) || matches!(
        error.raw_os_error(),
        Some(
            libc::ECONNREFUSED
                | libc::ENETUNREACH
                | libc::EHOSTUNREACH
                | libc::EHOSTDOWN
                | libc::ETIMEDOUT
                | libc::EACCES
                | libc::EPERM
                | libc::EADDRNOTAVAIL
                | libc::ECONNRESET
                | libc::ENETDOWN
        )
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    const TARGET: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1);

    #[tokio::test]
    async fn local_errors_and_panics_fail_closed() {
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::ENOBUFS] {
            let report = check_with(&[TARGET], |_| async move {
                Err::<(), _>(io::Error::from_raw_os_error(errno))
            })
            .await;
            assert!(!report.is_isolated());
            assert_eq!(report.targets(), "probe failed");
        }
        let other = SocketAddr::new(TARGET.ip(), 2);
        let report = check_with(&[TARGET, other], |addr| async move {
            assert_ne!(addr, other);
            Ok(())
        })
        .await;
        assert!(!report.is_isolated());
        assert_eq!(report.targets(), format!("{TARGET}, probe failed"));
    }

    #[tokio::test]
    async fn refusal_and_timeout_are_isolated() {
        let other = SocketAddr::new(TARGET.ip(), 2);
        let report = check_with(&[TARGET, other], |addr| async move {
            if addr == TARGET {
                std::future::pending::<()>().await;
            }
            Err::<(), _>(io::ErrorKind::ConnectionRefused.into())
        })
        .await;
        assert!(report.is_isolated());
    }

    #[tokio::test]
    async fn probe_failure_quarantines_until_recovery() {
        let isolated = AtomicBool::new(true);
        let first = AtomicBool::new(true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let watch = monitor(
            &isolated,
            Duration::from_millis(1),
            || {
                let errno = if first.swap(false, Ordering::Relaxed) {
                    libc::EMFILE
                } else {
                    libc::ECONNREFUSED
                };
                check_with(&[TARGET], move |_| async move {
                    Err::<(), _>(io::Error::from_raw_os_error(errno))
                })
            },
            |ok| {
                tx.send((ok, isolated.load(Ordering::Acquire))).unwrap();
            },
        );
        tokio::select! {
            _ = watch => unreachable!(),
            _ = time::sleep(Duration::from_secs(1)) => panic!("no recovery"),
            _ = async {
                assert_eq!(rx.recv().await, Some((false, false)));
                assert_eq!(rx.recv().await, Some((true, false)));
            } => assert!(isolated.load(Ordering::Acquire)),
        }
    }
}
