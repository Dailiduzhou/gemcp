#[path = "../src/worker/isolation.rs"]
pub mod isolation;

use std::{
    io::{self, Write},
    net::SocketAddr,
    process::Command,
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};

fn probe(target: SocketAddr, isolated: bool) {
    let output = Command::new(env!("CARGO_BIN_EXE_gemcp"))
        .env_clear()
        .env("GEMCP_FORBIDDEN_TARGETS", target.to_string())
        .arg("probe-isolation")
        .output()
        .unwrap();
    let expected = if isolated {
        "isolated\n".into()
    } else {
        format!("NOT isolated: {target}\n")
    };
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    assert_eq!(output.status.code(), Some(i32::from(!isolated)));
}

#[tokio::test]
async fn reachable_target_fails_check_and_closed_port_passes() {
    match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => {
            let addr = listener.local_addr().unwrap();
            let report = isolation::check(&[addr]).await;
            assert_eq!(report.reachable, [addr]);
            assert!(!report.is_isolated());
            probe(addr, false);
            drop(listener);
            assert!(isolation::check(&[addr]).await.is_isolated());
            probe(addr, true);
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            writeln!(io::stderr().lock(), "TCP bind denied ({error}). Testing reachable target with in-process connect and real blocked probe.").unwrap();
            let addr = "127.0.0.1:1".parse().unwrap();
            let report = isolation::check_with(&[addr], |_| async { Ok(()) }).await;
            assert_eq!(report.reachable, [addr]);
            assert!(!report.is_isolated());
            assert!(isolation::check(&[addr]).await.is_isolated());
            probe(addr, true);
        }
        Err(error) => panic!("TCP bind failed: {error}"),
    }
}

#[tokio::test]
async fn refused_and_unroutable_probes_are_parallel_and_bounded() {
    let dead = match TcpListener::bind("127.0.0.1:0").await {
        Ok(listener) => listener.local_addr().unwrap(),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            writeln!(
                io::stderr().lock(),
                "TCP bind denied ({error}). Using blocked loopback port and in-process timeouts."
            )
            .unwrap();
            "127.0.0.1:1".parse().unwrap()
        }
        Err(error) => panic!("TCP bind failed: {error}"),
    };
    let targets = [
        dead,
        "192.0.2.1:9".parse().unwrap(),
        "192.0.2.2:9".parse().unwrap(),
    ];
    let real = isolation::check(&targets);
    let stalled = isolation::check_with(&targets, |_| std::future::pending::<io::Result<()>>());
    let (real, stalled) = timeout(Duration::from_secs(3), async {
        tokio::join!(real, stalled)
    })
    .await
    .unwrap();
    assert!(real.is_isolated() && stalled.is_isolated());
}

#[test]
fn probe_and_worker_require_valid_targets_without_domain_or_credentials() {
    for cmd in ["probe-isolation", "worker"] {
        for value in [None, Some(""), Some("localhost:80"), Some("secret")] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_gemcp"));
            command.env_clear().arg(cmd);
            if let Some(value) = value {
                command.env("GEMCP_FORBIDDEN_TARGETS", value);
            }
            let output = command.output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("GEMCP_FORBIDDEN_TARGETS"));
            assert!(!stderr.contains("secret"));
        }
    }
}

#[tokio::test]
async fn monitor_remains_quarantined_while_recheck_is_pending() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let isolated = AtomicBool::new(false);
    let monitor = isolation::monitor(
        &isolated,
        Duration::from_millis(10),
        || async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            isolation::IsolationReport {
                probe_failed: false,
                reachable: vec![],
            }
        },
        |_| panic!("pending check should not change isolation"),
    );
    assert!(timeout(Duration::from_millis(100), monitor).await.is_err());
    assert!(!isolated.load(Ordering::Acquire));
}
