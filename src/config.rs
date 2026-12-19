use std::{
    env,
    ffi::OsString,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    str::FromStr,
};
use tracing_subscriber::EnvFilter;

use crate::error::ConfigError;

pub struct Config {
    pub domain: String,
    pub bind: IpAddr,
    pub port: u16,
    pub workers: Option<usize>,
    pub log_level: String,
    pub key_dir: PathBuf,
    pub rate_limit_per_minute: u32,
    pub max_body_bytes: usize,
    pub max_output_bytes: usize,
    pub max_jobs: usize,
    pub command_wait_secs: u64,
    pub command_timeout_secs: u64,
    pub workspace_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub worker_socket: Option<PathBuf>,
    pub worker_timeout_secs: u64,
    pub forbidden_targets: Vec<SocketAddr>,
    pub isolation_check_secs: u64,
}

pub(crate) fn valid_hostname(name: &str) -> bool {
    name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn parse<T: FromStr>(
    value: Option<OsString>,
    variable: &'static str,
    expected: &'static str,
    valid: impl Fn(&T) -> bool,
) -> Result<Option<T>, ConfigError> {
    value
        .map(|raw| {
            raw.to_str()
                .and_then(|s| s.parse().ok())
                .filter(valid)
                .ok_or(ConfigError { variable, expected })
        })
        .transpose()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Serve,
    Key,
    Worker,
}

impl Config {
    pub fn load() -> Result<Self, ConfigError> {
        Self::from_vars(|name| env::var_os(name), Mode::Serve)
    }

    pub fn for_key() -> Result<Self, ConfigError> {
        Self::from_vars(|name| env::var_os(name), Mode::Key)
    }

    pub fn for_worker() -> Result<Self, ConfigError> {
        Self::from_vars(|name| env::var_os(name), Mode::Worker)
    }

    pub fn for_probe() -> Result<Self, ConfigError> {
        Self::for_worker()
    }

    fn from_vars(get: impl Fn(&str) -> Option<OsString>, mode: Mode) -> Result<Self, ConfigError> {
        // Don't even look up gateway credentials or HTTP settings in the sandbox.
        let read = |name| {
            let relevant = match name {
                "GEMCP_LOG_LEVEL" => true,
                "GEMCP_WORKER_SOCKET" | "GEMCP_MAX_OUTPUT_BYTES" => mode != Mode::Key,
                "GEMCP_WORKER_TIMEOUT_SECS" => mode == Mode::Serve,
                "GEMCP_FORBIDDEN_TARGETS"
                | "GEMCP_MAX_JOBS"
                | "GEMCP_COMMAND_WAIT_SECS"
                | "GEMCP_COMMAND_TIMEOUT_SECS"
                | "GEMCP_ISOLATION_CHECK_SECS"
                | "GEMCP_WORKSPACE_DIR"
                | "GEMCP_CACHE_DIR" => mode == Mode::Worker,
                _ => mode != Mode::Worker,
            };
            (if relevant { get(name) } else { None }, name)
        };
        let (value, name) = read("GEMCP_DOMAIN");
        let expected = "a hostname without a scheme, port, path or whitespace";
        let domain = parse(value, name, expected, |s: &String| valid_hostname(s))?;
        if mode == Mode::Serve && domain.is_none() {
            return Err(ConfigError {
                variable: name,
                expected,
            });
        }
        let (value, name) = read("GEMCP_BIND");
        let bind =
            parse(value, name, "an IP address", |_| true)?.unwrap_or(IpAddr::from([127, 0, 0, 1]));
        let (value, name) = read("GEMCP_PORT");
        let port = parse(value, name, "an integer from 1 to 65535", |n| *n > 0)?.unwrap_or(8765);
        let (value, name) = read("GEMCP_WORKERS");
        let workers = parse(value, name, "a positive integer", |n| *n > 0)?;
        let (value, name) = read("GEMCP_LOG_LEVEL");
        let log_level = parse(value, name, "a valid EnvFilter directive", |s: &String| {
            !s.trim().is_empty() && EnvFilter::try_new(s).is_ok()
        })?
        .unwrap_or_else(|| "info".into());
        let (value, name) = read("GEMCP_KEY_DIR");
        let key_dir = PathBuf::from(value.unwrap_or_else(|| "./data/auth".into()));
        if key_dir.as_os_str().is_empty() {
            return Err(ConfigError {
                variable: name,
                expected: "a non-empty directory path",
            });
        }
        let (value, name) = read("GEMCP_RATE_LIMIT_PER_MINUTE");
        let rate_limit_per_minute = parse(value, name, "an integer from 1 to 100000", |n| {
            (1..=100_000).contains(n)
        })?
        .unwrap_or(120);
        let (value, name) = read("GEMCP_MAX_BODY_BYTES");
        let max_body_bytes = parse(value, name, "an integer from 1024 to 1048576", |n| {
            (1024..=1_048_576).contains(n)
        })?
        .unwrap_or(65_536);
        let (value, name) = read("GEMCP_MAX_OUTPUT_BYTES");
        let max_output_bytes = parse(value, name, "an integer from 1024 to 1048576", |n| {
            (1024..=1_048_576).contains(n)
        })?
        .unwrap_or(32_768);
        let (value, name) = read("GEMCP_MAX_JOBS");
        let max_jobs = parse(value, name, "an integer from 1 to 8", |n| {
            (1..=8).contains(n)
        })?
        .unwrap_or(2);
        let (value, name) = read("GEMCP_COMMAND_WAIT_SECS");
        let command_wait_secs = parse(value, name, "an integer from 1 to 60", |n| {
            (1..=60).contains(n)
        })?
        .unwrap_or(5);
        let (value, name) = read("GEMCP_COMMAND_TIMEOUT_SECS");
        let command_timeout_secs = parse(value, name, "an integer from 1 to 1800", |n| {
            (1..=1800).contains(n)
        })?
        .unwrap_or(600);
        let directory = |name, default: &str| {
            let (value, variable) = read(name);
            let path = value.map(PathBuf::from).unwrap_or_else(|| default.into());
            if path.as_os_str().is_empty() {
                Err(ConfigError {
                    variable,
                    expected: "a non-empty directory path",
                })
            } else {
                Ok(path)
            }
        };
        let workspace_dir = directory("GEMCP_WORKSPACE_DIR", "/workspace")?;
        let cache_dir = directory("GEMCP_CACHE_DIR", "/cache")?;
        let (value, variable) = read("GEMCP_WORKER_SOCKET");
        let worker_socket = value
            .map(PathBuf::from)
            .or_else(|| (mode == Mode::Worker).then(|| PathBuf::from("/run/gemcp/worker.sock")));
        if worker_socket
            .as_ref()
            .is_some_and(|p| !(1..=90).contains(&p.as_os_str().len()))
        {
            return Err(ConfigError {
                variable,
                expected: "a socket path of 1 to 90 bytes",
            });
        }
        let (value, name) = read("GEMCP_WORKER_TIMEOUT_SECS");
        let worker_timeout_secs = parse(value, name, "an integer from 1 to 300", |n| {
            (1..=300).contains(n)
        })?
        .unwrap_or(30);
        let (value, name) = read("GEMCP_ISOLATION_CHECK_SECS");
        let isolation_check_secs = parse(value, name, "an integer from 5 to 3600", |n| {
            (5..=3600).contains(n)
        })?
        .unwrap_or(30);
        let mut forbidden_targets = Vec::new();
        if mode == Mode::Worker {
            let (value, variable) = read("GEMCP_FORBIDDEN_TARGETS");
            forbidden_targets = value
                .as_deref()
                .and_then(|v| v.to_str())
                .and_then(|v| {
                    v.split(',')
                        .map(|s| s.trim().parse().ok())
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or(ConfigError {
                    variable,
                    expected: "a non-empty comma-separated list of IP:port targets",
                })?;
        }
        Ok(Self {
            domain: domain.unwrap_or_default(),
            bind,
            port,
            workers,
            log_level,
            key_dir,
            rate_limit_per_minute,
            max_body_bytes,
            max_output_bytes,
            max_jobs,
            command_wait_secs,
            command_timeout_secs,
            workspace_dir,
            cache_dir,
            worker_socket,
            worker_timeout_secs,
            isolation_check_secs,
            forbidden_targets,
        })
    }

    pub fn endpoint(&self, key: &str) -> String {
        if self.domain.is_empty() {
            format!("http://127.0.0.1:{}/mcp/{key}", self.port)
        } else {
            format!("https://{}/mcp/{key}", self.domain)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(vars: &[(&str, &str)], serve: bool) -> Result<Config, ConfigError> {
        Config::from_vars(
            |name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.into()),
            if serve { Mode::Serve } else { Mode::Key },
        )
    }

    #[test]
    fn defaults_and_endpoint() {
        assert_eq!(config(&[], true).err().unwrap().variable, "GEMCP_DOMAIN");
        let cfg = config(&[], false).unwrap();
        assert_eq!(cfg.endpoint("key"), "http://127.0.0.1:8765/mcp/key");
        assert_eq!(cfg.bind.to_string(), "127.0.0.1");
        assert_eq!(cfg.workers, None);
        assert_eq!(cfg.log_level, "info");
        assert_eq!(cfg.key_dir, PathBuf::from("./data/auth"));
        assert_eq!(cfg.rate_limit_per_minute, 120);
        assert_eq!(cfg.max_body_bytes, 65536);
        assert_eq!(cfg.max_output_bytes, 32768);
    }

    #[test]
    fn worker_settings_are_separate_and_fail_closed() {
        let load = |targets: Option<&str>, interval: &str| {
            Config::from_vars(
                |name| match name {
                    "GEMCP_FORBIDDEN_TARGETS" => targets.map(Into::into),
                    "GEMCP_ISOLATION_CHECK_SECS" => Some(interval.into()),
                    "GEMCP_DOMAIN" | "GEMCP_KEY_DIR" => panic!("gateway setting read"),
                    _ => None,
                },
                Mode::Worker,
            )
        };
        for targets in [
            None,
            Some(""),
            Some("host:80"),
            Some("127.0.0.1:1,"),
            Some("::1:80"),
        ] {
            let error = load(targets, "5").err().unwrap();
            assert_eq!(error.variable, "GEMCP_FORBIDDEN_TARGETS");
            assert!(!error.to_string().contains("host:80"));
        }
        let targets = Some("127.0.0.1:80, [::1]:443");
        for interval in ["4", "3601"] {
            assert_eq!(
                load(targets, interval).err().unwrap().variable,
                "GEMCP_ISOLATION_CHECK_SECS"
            );
        }
        let cfg = load(targets, "5").unwrap();
        assert_eq!(cfg.max_jobs, 2);
        assert_eq!(cfg.command_wait_secs, 5);
        assert_eq!(cfg.command_timeout_secs, 600);
        assert_eq!(cfg.forbidden_targets.len(), 2);
        assert_eq!(cfg.workspace_dir, PathBuf::from("/workspace"));
        assert_eq!(cfg.cache_dir, PathBuf::from("/cache"));
        assert_eq!(cfg.worker_socket, Some("/run/gemcp/worker.sock".into()));
        let cfg = config(&[("GEMCP_DOMAIN", "localhost")], true).unwrap();
        assert_eq!(cfg.worker_socket, None);
        assert_eq!(cfg.worker_timeout_secs, 30);
    }

    #[test]
    fn workspace_settings_only_apply_to_workers() {
        for mode in [Mode::Serve, Mode::Key] {
            let cfg = Config::from_vars(
                |name| match name {
                    "GEMCP_WORKSPACE_DIR"
                    | "GEMCP_CACHE_DIR"
                    | "GEMCP_MAX_JOBS"
                    | "GEMCP_COMMAND_WAIT_SECS"
                    | "GEMCP_COMMAND_TIMEOUT_SECS" => panic!("worker setting read"),
                    "GEMCP_DOMAIN" => Some("localhost".into()),
                    "GEMCP_MAX_OUTPUT_BYTES" if mode == Mode::Key => panic!("tool setting read"),
                    "GEMCP_MAX_OUTPUT_BYTES" => Some("1024".into()),
                    _ => None,
                },
                mode,
            )
            .unwrap();
            assert_eq!(
                cfg.max_output_bytes,
                if mode == Mode::Serve { 1024 } else { 32768 }
            );
        }
        let cfg = Config::from_vars(
            |name| match name {
                "GEMCP_WORKSPACE_DIR" => Some("work".into()),
                "GEMCP_CACHE_DIR" => Some("cache".into()),
                "GEMCP_MAX_OUTPUT_BYTES" => Some("1048576".into()),
                "GEMCP_FORBIDDEN_TARGETS" => Some("127.0.0.1:1".into()),
                _ => None,
            },
            Mode::Worker,
        )
        .unwrap();
        assert_eq!(cfg.max_output_bytes, 1048576);
        assert_eq!(cfg.workspace_dir, PathBuf::from("work"));
        assert_eq!(cfg.cache_dir, PathBuf::from("cache"));
    }

    #[test]
    fn worker_job_limits() {
        for (name, max) in [
            ("GEMCP_MAX_JOBS", 8),
            ("GEMCP_COMMAND_WAIT_SECS", 60),
            ("GEMCP_COMMAND_TIMEOUT_SECS", 1800),
        ] {
            let load = |value: &str| {
                Config::from_vars(
                    |key| match key {
                        "GEMCP_FORBIDDEN_TARGETS" => Some("127.0.0.1:1".into()),
                        _ if key == name => Some(value.into()),
                        _ => None,
                    },
                    Mode::Worker,
                )
            };
            for value in [1, max] {
                let cfg = load(&value.to_string()).unwrap();
                let actual = match name {
                    "GEMCP_MAX_JOBS" => cfg.max_jobs as u64,
                    "GEMCP_COMMAND_WAIT_SECS" => cfg.command_wait_secs,
                    _ => cfg.command_timeout_secs,
                };
                assert_eq!(actual, value);
            }
            for value in ["0", "bad", &(max + 1).to_string()] {
                assert_eq!(load(value).err().unwrap().variable, name);
            }
        }
    }

    #[test]
    fn valid_overrides() {
        let cfg = config(
            &[
                ("GEMCP_DOMAIN", "mcp-1.example.com"),
                ("GEMCP_BIND", "0.0.0.0"),
                ("GEMCP_PORT", "65535"),
                ("GEMCP_WORKERS", "2"),
                ("GEMCP_LOG_LEVEL", "gemcp=debug,info"),
                ("GEMCP_KEY_DIR", "keys"),
                ("GEMCP_RATE_LIMIT_PER_MINUTE", "100000"),
                ("GEMCP_MAX_BODY_BYTES", "1024"),
            ],
            true,
        )
        .unwrap();
        assert_eq!(cfg.endpoint("key"), "https://mcp-1.example.com/mcp/key");
        assert_eq!(cfg.bind.to_string(), "0.0.0.0");
        assert_eq!(cfg.port, 65535);
        assert_eq!(cfg.workers, Some(2));
        assert_eq!(cfg.log_level, "gemcp=debug,info");
        assert_eq!(cfg.key_dir, PathBuf::from("keys"));
        assert_eq!(cfg.rate_limit_per_minute, 100000);
        assert_eq!(cfg.max_body_bytes, 1024);
    }

    #[test]
    fn rejects_invalid_settings_without_echoing_input() {
        for (name, values) in [
            (
                "GEMCP_DOMAIN",
                &[
                    "",
                    "https://host",
                    "a/b",
                    "a b",
                    "x:1",
                    "x..y",
                    "-host",
                    "x?key",
                ][..],
            ),
            ("GEMCP_WORKER_SOCKET", &["", &"界".repeat(31)]),
            ("GEMCP_WORKER_TIMEOUT_SECS", &["0", "301"]),
            ("GEMCP_BIND", &["bad-ip"]),
            ("GEMCP_PORT", &["0", "65536", "x"]),
            ("GEMCP_WORKERS", &["0", "-1"]),
            ("GEMCP_KEY_DIR", &[""]),
            ("GEMCP_LOG_LEVEL", &["", "gemcp=bad-level"]),
            ("GEMCP_RATE_LIMIT_PER_MINUTE", &["0", "100001"]),
            ("GEMCP_MAX_BODY_BYTES", &["1023", "1048577"]),
            ("GEMCP_MAX_OUTPUT_BYTES", &["1023", "1048577", "bad-level"]),
        ] {
            for value in values {
                let error = config(&[(name, value), ("GEMCP_DOMAIN", "localhost")], true)
                    .err()
                    .unwrap();
                assert_eq!(error.variable, name);
                assert!(error.to_string().contains(name));
                assert!(!error.to_string().contains("bad-level"));
            }
        }
    }
}
