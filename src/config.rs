use std::{
    env,
    ffi::OsString,
    fmt,
    net::{IpAddr, SocketAddr},
    num::NonZeroUsize,
    path::PathBuf,
    str::FromStr,
};
use tracing_subscriber::EnvFilter;

use crate::error::ConfigError;

pub(crate) const MIN_OUTPUT_BYTES: usize = 1024;
pub(crate) const MAX_OUTPUT_BYTES: usize = 1_048_576;

pub(crate) fn clamp_output_bytes(value: u64) -> usize {
    usize::try_from(value)
        .unwrap_or(MAX_OUTPUT_BYTES)
        .clamp(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES)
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hostname(String);

impl Hostname {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Hostname {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        valid_hostname(name)
            .then(|| Self(name.to_owned()))
            .ok_or(())
    }
}

impl fmt::Display for Hostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForbiddenTargets(Vec<SocketAddr>);

impl ForbiddenTargets {
    pub fn try_new(targets: Vec<SocketAddr>) -> Option<Self> {
        (!targets.is_empty()).then_some(Self(targets))
    }

    pub fn as_slice(&self) -> &[SocketAddr] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<SocketAddr> {
        self.0
    }
}

impl FromStr for ForbiddenTargets {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let targets = value
            .split(',')
            .map(|item| item.trim().parse().map_err(|_| ()))
            .collect::<Result<_, _>>()?;
        Self::try_new(targets).ok_or(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobLimits {
    pub max_jobs: usize,
    pub wait_secs: u64,
    pub timeout_secs: u64,
}

#[derive(Debug)]
pub struct Loaded<T> {
    pub config: T,
    pub logging: EnvFilter,
}

#[derive(Debug)]
pub struct ServeConfig {
    pub domain: Hostname,
    pub bind: IpAddr,
    pub port: u16,
    pub workers: Option<NonZeroUsize>,
    pub key_dir: PathBuf,
    pub rate_limit_per_minute: u32,
    pub max_body_bytes: usize,
    pub max_output_bytes: usize,
    pub worker_socket: Option<PathBuf>,
    pub worker_timeout_secs: u64,
}

#[derive(Debug)]
pub struct KeyConfig {
    pub domain: Option<Hostname>,
    pub port: u16,
    pub key_dir: PathBuf,
}

#[derive(Debug)]
pub struct WorkerConfig {
    pub worker_socket: PathBuf,
    pub workspace_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub max_output_bytes: usize,
    pub jobs: JobLimits,
    pub forbidden_targets: ForbiddenTargets,
    pub isolation_check_secs: u64,
}

#[derive(Debug)]
pub struct ProbeConfig {
    pub forbidden_targets: ForbiddenTargets,
}

// Keep bounds as plain decimal literals so the public diagnostic matches the range.
macro_rules! bounded {
    ($env:expr, $name:literal, $min:literal..=$max:literal, $default:literal) => {{
        const EXPECTED: &str = concat!(
            "an integer from ",
            stringify!($min),
            " to ",
            stringify!($max)
        );
        let value = $env.optional($name, EXPECTED)?.unwrap_or($default);
        if !($min..=$max).contains(&value) {
            return Err(ConfigError {
                variable: $name,
                expected: EXPECTED,
            });
        }
        value
    }};
}

struct Env<F>(F);

impl<F: Fn(&str) -> Option<OsString>> Env<F> {
    fn optional<T: FromStr>(
        &self,
        variable: &'static str,
        expected: &'static str,
    ) -> Result<Option<T>, ConfigError> {
        (self.0)(variable)
            .map(|raw| {
                raw.to_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or(ConfigError { variable, expected })
            })
            .transpose()
    }

    fn required<T: FromStr>(
        &self,
        variable: &'static str,
        expected: &'static str,
    ) -> Result<T, ConfigError> {
        self.optional(variable, expected)?
            .ok_or(ConfigError { variable, expected })
    }

    fn directory(&self, variable: &'static str, default: &str) -> Result<PathBuf, ConfigError> {
        let path = (self.0)(variable).unwrap_or_else(|| default.into());
        if path.is_empty() {
            return Err(ConfigError {
                variable,
                expected: "a non-empty directory path",
            });
        }
        Ok(path.into())
    }

    fn logging(&self) -> Result<EnvFilter, ConfigError> {
        let variable = "GEMCP_LOG_LEVEL";
        let level = (self.0)(variable).unwrap_or_else(|| "info".into());
        level
            .to_str()
            .filter(|s| !s.trim().is_empty())
            .and_then(|s| EnvFilter::try_new(s).ok())
            .ok_or(ConfigError {
                variable,
                expected: "a valid EnvFilter directive",
            })
    }

    fn output_limit(&self) -> Result<usize, ConfigError> {
        Ok(bounded!(
            self,
            "GEMCP_MAX_OUTPUT_BYTES",
            1024..=1048576,
            32_768
        ))
    }

    fn optional_socket(&self) -> Result<Option<PathBuf>, ConfigError> {
        let variable = "GEMCP_WORKER_SOCKET";
        let socket = (self.0)(variable).map(PathBuf::from);
        if socket
            .as_ref()
            .is_some_and(|p| !(1..=90).contains(&p.as_os_str().len()))
        {
            return Err(ConfigError {
                variable,
                expected: "a socket path of 1 to 90 bytes",
            });
        }
        Ok(socket)
    }

    fn worker_socket(&self) -> Result<PathBuf, ConfigError> {
        Ok(self
            .optional_socket()?
            .unwrap_or_else(|| "/run/gemcp/worker.sock".into()))
    }
}

const DOMAIN_EXPECTED: &str = "a hostname without a scheme, port, path or whitespace";

struct GatewayBase {
    bind: IpAddr,
    port: u16,
    workers: Option<NonZeroUsize>,
    logging: EnvFilter,
    key_dir: PathBuf,
    rate_limit_per_minute: u32,
    max_body_bytes: usize,
}

impl GatewayBase {
    fn read(env: &Env<impl Fn(&str) -> Option<OsString>>) -> Result<Self, ConfigError> {
        // Key commands validate the same gateway settings in the same order as serve.
        Ok(Self {
            bind: env
                .optional("GEMCP_BIND", "an IP address")?
                .unwrap_or_else(|| [127, 0, 0, 1].into()),
            port: bounded!(env, "GEMCP_PORT", 1..=65535, 8765),
            workers: env.optional("GEMCP_WORKERS", "a positive integer")?,
            logging: env.logging()?,
            key_dir: env.directory("GEMCP_KEY_DIR", "./data/auth")?,
            rate_limit_per_minute: bounded!(env, "GEMCP_RATE_LIMIT_PER_MINUTE", 1..=100000, 120),
            max_body_bytes: bounded!(env, "GEMCP_MAX_BODY_BYTES", 1024..=1048576, 65_536),
        })
    }
}

impl ServeConfig {
    pub fn load() -> Result<Loaded<Self>, ConfigError> {
        Self::from_vars(|name| env::var_os(name))
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<OsString>) -> Result<Loaded<Self>, ConfigError> {
        let env = Env(get);
        let domain = env.required("GEMCP_DOMAIN", DOMAIN_EXPECTED)?;
        let base = GatewayBase::read(&env)?;
        Ok(Loaded {
            logging: base.logging,
            config: Self {
                domain,
                bind: base.bind,
                port: base.port,
                workers: base.workers,
                key_dir: base.key_dir,
                rate_limit_per_minute: base.rate_limit_per_minute,
                max_body_bytes: base.max_body_bytes,
                max_output_bytes: env.output_limit()?,
                worker_socket: env.optional_socket()?,
                worker_timeout_secs: bounded!(env, "GEMCP_WORKER_TIMEOUT_SECS", 1..=300, 30),
            },
        })
    }
}

impl KeyConfig {
    pub fn load() -> Result<Loaded<Self>, ConfigError> {
        Self::from_vars(|name| env::var_os(name))
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<OsString>) -> Result<Loaded<Self>, ConfigError> {
        let env = Env(get);
        let domain = env.optional("GEMCP_DOMAIN", DOMAIN_EXPECTED)?;
        let base = GatewayBase::read(&env)?;
        Ok(Loaded {
            logging: base.logging,
            config: Self {
                domain,
                port: base.port,
                key_dir: base.key_dir,
            },
        })
    }

    pub fn endpoint(&self, key: &str) -> String {
        match &self.domain {
            Some(domain) => format!("https://{domain}/mcp/{key}"),
            None => format!("http://127.0.0.1:{}/mcp/{key}", self.port),
        }
    }
}

impl WorkerConfig {
    pub fn load() -> Result<Loaded<Self>, ConfigError> {
        Self::from_vars(|name| env::var_os(name))
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<OsString>) -> Result<Loaded<Self>, ConfigError> {
        let env = Env(get);
        Ok(Loaded {
            logging: env.logging()?,
            config: Self {
                max_output_bytes: env.output_limit()?,
                jobs: JobLimits {
                    max_jobs: bounded!(env, "GEMCP_MAX_JOBS", 1..=8, 2),
                    wait_secs: bounded!(env, "GEMCP_COMMAND_WAIT_SECS", 1..=60, 5),
                    timeout_secs: bounded!(env, "GEMCP_COMMAND_TIMEOUT_SECS", 1..=1800, 600),
                },
                workspace_dir: env.directory("GEMCP_WORKSPACE_DIR", "/workspace")?,
                cache_dir: env.directory("GEMCP_CACHE_DIR", "/cache")?,
                worker_socket: env.worker_socket()?,
                isolation_check_secs: bounded!(env, "GEMCP_ISOLATION_CHECK_SECS", 5..=3600, 30),
                forbidden_targets: env.required(
                    "GEMCP_FORBIDDEN_TARGETS",
                    "a non-empty comma-separated list of IP:port targets",
                )?,
            },
        })
    }
}

impl ProbeConfig {
    pub fn load() -> Result<Self, ConfigError> {
        Ok(Self::from_worker(WorkerConfig::load()?))
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, ConfigError> {
        Ok(Self::from_worker(WorkerConfig::from_vars(get)?))
    }

    fn from_worker(worker: Loaded<WorkerConfig>) -> Self {
        Self {
            forbidden_targets: worker.config.forbidden_targets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const DOMAIN: (&str, &str) = ("GEMCP_DOMAIN", "localhost");
    const TARGETS: (&str, &str) = ("GEMCP_FORBIDDEN_TARGETS", "127.0.0.1:80, [::1]:443");

    fn vars<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, v)| v.into())
        }
    }

    #[test]
    fn output_clamp_matches_environment_bounds() {
        let min = clamp_output_bytes(0);
        let max = clamp_output_bytes(u64::MAX);
        for value in [min - 1, min, max, max + 1] {
            let parsed =
                Env(vars(&[("GEMCP_MAX_OUTPUT_BYTES", &value.to_string())])).output_limit();
            assert_eq!(parsed.ok(), (min..=max).contains(&value).then_some(value));
        }
    }

    #[test]
    fn gateway_defaults() {
        assert_eq!(
            ServeConfig::from_vars(vars(&[])).unwrap_err().variable,
            DOMAIN.0
        );
        let key = KeyConfig::from_vars(vars(&[])).unwrap();
        assert_eq!(key.logging.to_string(), "info");
        assert_eq!(key.config.domain, None);
        assert_eq!(key.config.endpoint("key"), "http://127.0.0.1:8765/mcp/key");
        let Loaded {
            config: cfg,
            logging,
        } = ServeConfig::from_vars(vars(&[DOMAIN])).unwrap();
        assert_eq!(cfg.domain.as_str(), "localhost");
        assert_eq!(cfg.bind.to_string(), "127.0.0.1");
        assert_eq!(cfg.port, 8765);
        assert_eq!(cfg.workers, None);
        assert_eq!(logging.to_string(), "info");
        assert_eq!(cfg.key_dir, PathBuf::from("./data/auth"));
        assert_eq!(key.config.key_dir, cfg.key_dir);
        assert_eq!(cfg.rate_limit_per_minute, 120);
        assert_eq!(cfg.max_body_bytes, 65536);
        assert_eq!(cfg.max_output_bytes, 32768);
        assert_eq!(cfg.worker_socket, None);
        assert_eq!(cfg.worker_timeout_secs, 30);
    }

    #[test]
    fn gateway_overrides() {
        let pairs = [
            ("GEMCP_DOMAIN", "mcp-1.example.com"),
            ("GEMCP_BIND", "0.0.0.0"),
            ("GEMCP_PORT", "65535"),
            ("GEMCP_WORKERS", "2"),
            ("GEMCP_LOG_LEVEL", "gemcp=debug,info"),
            ("GEMCP_KEY_DIR", "keys"),
            ("GEMCP_RATE_LIMIT_PER_MINUTE", "100000"),
            ("GEMCP_MAX_BODY_BYTES", "1024"),
            ("GEMCP_MAX_OUTPUT_BYTES", "1024"),
            ("GEMCP_WORKER_SOCKET", "worker.sock"),
            ("GEMCP_WORKER_TIMEOUT_SECS", "300"),
        ];
        let Loaded {
            config: cfg,
            logging,
        } = ServeConfig::from_vars(vars(&pairs)).unwrap();
        assert_eq!(cfg.domain.as_str(), "mcp-1.example.com");
        assert_eq!(cfg.bind.to_string(), "0.0.0.0");
        assert_eq!(cfg.port, 65535);
        assert_eq!(cfg.workers, NonZeroUsize::new(2));
        assert_eq!(logging.to_string(), "gemcp=debug,info");
        assert_eq!(cfg.key_dir, PathBuf::from("keys"));
        assert_eq!(cfg.rate_limit_per_minute, 100000);
        assert_eq!(cfg.max_body_bytes, 1024);
        assert_eq!(cfg.max_output_bytes, 1024);
        assert_eq!(cfg.worker_socket, Some("worker.sock".into()));
        assert_eq!(cfg.worker_timeout_secs, 300);
        let key = KeyConfig::from_vars(vars(&pairs)).unwrap();
        assert_eq!(key.logging.to_string(), logging.to_string());
        assert_eq!(key.config.key_dir, cfg.key_dir);
        assert_eq!(key.config.port, cfg.port);
        assert_eq!(
            key.config.endpoint("key"),
            "https://mcp-1.example.com/mcp/key"
        );
        let local = KeyConfig::from_vars(vars(&[("GEMCP_PORT", "80")])).unwrap();
        assert_eq!(local.config.endpoint("key"), "http://127.0.0.1:80/mcp/key");
    }

    #[test]
    fn worker_and_probe_defaults() {
        let Loaded {
            config: cfg,
            logging,
        } = WorkerConfig::from_vars(vars(&[TARGETS])).unwrap();
        assert_eq!(logging.to_string(), "info");
        assert_eq!(cfg.worker_socket, PathBuf::from("/run/gemcp/worker.sock"));
        assert_eq!(cfg.workspace_dir, PathBuf::from("/workspace"));
        assert_eq!(cfg.cache_dir, PathBuf::from("/cache"));
        assert_eq!(cfg.max_output_bytes, 32768);
        assert_eq!(
            cfg.jobs,
            JobLimits {
                max_jobs: 2,
                wait_secs: 5,
                timeout_secs: 600
            }
        );
        assert_eq!(cfg.isolation_check_secs, 30);
        let probe = ProbeConfig::from_vars(vars(&[TARGETS])).unwrap();
        assert_eq!(probe.forbidden_targets, cfg.forbidden_targets);
        assert_eq!(
            probe.forbidden_targets.as_slice(),
            &[
                "127.0.0.1:80".parse::<SocketAddr>().unwrap(),
                "[::1]:443".parse().unwrap()
            ]
        );
    }

    #[test]
    fn worker_and_probe_overrides() {
        let pairs = [
            ("GEMCP_FORBIDDEN_TARGETS", "127.0.0.1:1"),
            ("GEMCP_LOG_LEVEL", "warn"),
            ("GEMCP_WORKSPACE_DIR", "work"),
            ("GEMCP_CACHE_DIR", "cache"),
            ("GEMCP_WORKER_SOCKET", "w"),
            ("GEMCP_MAX_OUTPUT_BYTES", "1048576"),
            ("GEMCP_ISOLATION_CHECK_SECS", "5"),
            ("GEMCP_MAX_JOBS", "8"),
            ("GEMCP_COMMAND_WAIT_SECS", "60"),
            ("GEMCP_COMMAND_TIMEOUT_SECS", "1800"),
        ];
        let Loaded {
            config: cfg,
            logging,
        } = WorkerConfig::from_vars(vars(&pairs)).unwrap();
        assert_eq!(logging.to_string(), "warn");
        assert_eq!(cfg.workspace_dir, PathBuf::from("work"));
        assert_eq!(cfg.cache_dir, PathBuf::from("cache"));
        assert_eq!(cfg.worker_socket, PathBuf::from("w"));
        assert_eq!(cfg.max_output_bytes, 1048576);
        assert_eq!(
            cfg.jobs,
            JobLimits {
                max_jobs: 8,
                wait_secs: 60,
                timeout_secs: 1800
            }
        );
        assert_eq!(cfg.isolation_check_secs, 5);
        let probe = ProbeConfig::from_vars(vars(&pairs)).unwrap();
        assert_eq!(probe.forbidden_targets, cfg.forbidden_targets);
        assert_eq!(
            probe.forbidden_targets.into_vec(),
            vec![SocketAddr::from(([127, 0, 0, 1], 1))]
        );
    }

    #[test]
    fn modes_only_read_their_settings_in_order() {
        let gateway = [
            "GEMCP_DOMAIN",
            "GEMCP_BIND",
            "GEMCP_PORT",
            "GEMCP_WORKERS",
            "GEMCP_LOG_LEVEL",
            "GEMCP_KEY_DIR",
            "GEMCP_RATE_LIMIT_PER_MINUTE",
            "GEMCP_MAX_BODY_BYTES",
        ];
        let mut serve = gateway.to_vec();
        serve.extend([
            "GEMCP_MAX_OUTPUT_BYTES",
            "GEMCP_WORKER_SOCKET",
            "GEMCP_WORKER_TIMEOUT_SECS",
        ]);
        let worker = [
            "GEMCP_LOG_LEVEL",
            "GEMCP_MAX_OUTPUT_BYTES",
            "GEMCP_MAX_JOBS",
            "GEMCP_COMMAND_WAIT_SECS",
            "GEMCP_COMMAND_TIMEOUT_SECS",
            "GEMCP_WORKSPACE_DIR",
            "GEMCP_CACHE_DIR",
            "GEMCP_WORKER_SOCKET",
            "GEMCP_ISOLATION_CHECK_SECS",
            "GEMCP_FORBIDDEN_TARGETS",
        ];
        fn check(expected: &[&str], load: impl FnOnce(&dyn Fn(&str) -> Option<OsString>)) {
            let index = Cell::new(0);
            load(&|name| {
                let i = index.get();
                assert_eq!(expected.get(i), Some(&name), "unexpected lookup of {name}");
                index.set(i + 1);
                vars(&[DOMAIN, TARGETS])(name)
            });
            assert_eq!(index.get(), expected.len());
        }
        check(&gateway, |get| {
            KeyConfig::from_vars(get).unwrap();
        });
        check(&serve, |get| {
            ServeConfig::from_vars(get).unwrap();
        });
        check(&worker, |get| {
            WorkerConfig::from_vars(get).unwrap();
        });
        check(&worker, |get| {
            ProbeConfig::from_vars(get).unwrap();
        });
    }

    #[test]
    fn forbidden_targets_fail_closed() {
        assert!(ForbiddenTargets::try_new(vec![]).is_none());
        for value in [
            None,
            Some(""),
            Some("host:80"),
            Some("127.0.0.1:1,"),
            Some(",127.0.0.1:1"),
            Some("127.0.0.1:1,,127.0.0.1:2"),
            Some("127.0.0.1:1,   "),
            Some("::1:80"),
            Some("127.0.0.1:1,host:80"),
        ] {
            let get = |name: &str| {
                if name == TARGETS.0 {
                    value.map(Into::into)
                } else {
                    None
                }
            };
            for err in [
                WorkerConfig::from_vars(get).unwrap_err(),
                ProbeConfig::from_vars(get).unwrap_err(),
            ] {
                assert_eq!(err.variable, TARGETS.0);
                assert_eq!(
                    err.to_string(),
                    "GEMCP_FORBIDDEN_TARGETS must be a non-empty comma-separated list of IP:port targets"
                );
            }
        }
    }

    #[test]
    fn hostname_boundaries() {
        let label = "a".repeat(63);
        let full = format!("{label}.{label}.{label}.{}", "a".repeat(61));
        for name in ["localhost", &label, &full] {
            assert_eq!(name.parse::<Hostname>().unwrap().as_str(), name);
        }
        for name in [
            "-host",
            "host-",
            "host.",
            &"a".repeat(64),
            &format!("{full}a"),
        ] {
            assert!(name.parse::<Hostname>().is_err());
        }
    }

    #[test]
    fn socket_limit_counts_bytes() {
        for path in [
            "a".repeat(90),
            "a".repeat(91),
            "界".repeat(30),
            "界".repeat(31),
        ] {
            let pairs = [DOMAIN, TARGETS, ("GEMCP_WORKER_SOCKET", &path)];
            let serve = ServeConfig::from_vars(vars(&pairs));
            let worker = WorkerConfig::from_vars(vars(&pairs));
            if path.len() == 90 {
                assert_eq!(
                    serve.unwrap().config.worker_socket,
                    Some(path.clone().into())
                );
                assert_eq!(worker.unwrap().config.worker_socket, PathBuf::from(path));
            } else {
                assert_eq!(serve.unwrap_err().variable, "GEMCP_WORKER_SOCKET");
                assert_eq!(worker.unwrap_err().variable, "GEMCP_WORKER_SOCKET");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_preserved_and_text_is_sanitized() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(b"secret\xff".to_vec());
        let get = |name: &str| match name {
            "GEMCP_KEY_DIR" | "GEMCP_WORKSPACE_DIR" | "GEMCP_CACHE_DIR" | "GEMCP_WORKER_SOCKET" => {
                Some(raw.clone())
            }
            _ => vars(&[DOMAIN, TARGETS])(name),
        };
        let serve = ServeConfig::from_vars(get).unwrap().config;
        let worker = WorkerConfig::from_vars(get).unwrap().config;
        let key = KeyConfig::from_vars(get).unwrap().config;
        for path in [
            serve.key_dir,
            key.key_dir,
            serve.worker_socket.unwrap(),
            worker.workspace_dir,
            worker.cache_dir,
            worker.worker_socket,
        ] {
            assert_eq!(path.as_os_str(), raw);
        }
        for field in ["GEMCP_DOMAIN", "GEMCP_PORT", "GEMCP_LOG_LEVEL"] {
            let err =
                KeyConfig::from_vars(|name| (name == field).then(|| raw.clone())).unwrap_err();
            assert_eq!(err.variable, field);
            assert!(!err.to_string().contains("secret"));
            assert!(!err.to_string().contains('�'));
        }
    }

    #[test]
    fn probe_validates_worker_settings() {
        for (name, value) in [
            ("GEMCP_ISOLATION_CHECK_SECS", "4"),
            ("GEMCP_ISOLATION_CHECK_SECS", "3601"),
            ("GEMCP_LOG_LEVEL", "gemcp=bad-level"),
            ("GEMCP_WORKSPACE_DIR", ""),
            ("GEMCP_CACHE_DIR", ""),
            ("GEMCP_WORKER_SOCKET", ""),
            ("GEMCP_MAX_JOBS", "0"),
            ("GEMCP_MAX_OUTPUT_BYTES", "1"),
        ] {
            let pairs = [(name, value), TARGETS];
            let err = WorkerConfig::from_vars(vars(&pairs)).unwrap_err();
            assert_eq!(err.variable, name);
            assert!(!err.to_string().contains("bad-level"));
            assert_eq!(
                ProbeConfig::from_vars(vars(&pairs))
                    .unwrap_err()
                    .to_string(),
                err.to_string()
            );
        }
    }
    #[test]
    fn worker_job_limits() {
        for (name, max) in [
            ("GEMCP_MAX_JOBS", 8),
            ("GEMCP_COMMAND_WAIT_SECS", 60),
            ("GEMCP_COMMAND_TIMEOUT_SECS", 1800),
        ] {
            let load = |value: &str| WorkerConfig::from_vars(vars(&[(name, value), TARGETS]));
            for value in [1, max] {
                let cfg = load(&value.to_string()).unwrap().config.jobs;
                let actual = match name {
                    "GEMCP_MAX_JOBS" => cfg.max_jobs as u64,
                    "GEMCP_COMMAND_WAIT_SECS" => cfg.wait_secs,
                    _ => cfg.timeout_secs,
                };
                assert_eq!(actual, value);
            }
            for value in ["0", "bad", &(max + 1).to_string()] {
                assert_eq!(load(value).err().unwrap().variable, name);
            }
        }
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
            ("GEMCP_LOG_LEVEL", &["", "   ", "gemcp=bad-level"]),
            ("GEMCP_RATE_LIMIT_PER_MINUTE", &["0", "100001"]),
            ("GEMCP_MAX_BODY_BYTES", &["1023", "1048577"]),
            ("GEMCP_MAX_OUTPUT_BYTES", &["1023", "1048577", "bad-level"]),
        ] {
            for value in values {
                let pairs = [(name, *value), DOMAIN];
                let error = ServeConfig::from_vars(vars(&pairs)).unwrap_err();
                if !matches!(
                    name,
                    "GEMCP_WORKER_SOCKET" | "GEMCP_WORKER_TIMEOUT_SECS" | "GEMCP_MAX_OUTPUT_BYTES"
                ) {
                    assert_eq!(
                        KeyConfig::from_vars(vars(&pairs)).unwrap_err().to_string(),
                        error.to_string()
                    );
                }
                assert_eq!(error.variable, name);
                assert!(error.to_string().contains(name));
                assert!(!error.to_string().contains("bad-level"));
            }
        }
    }
}
