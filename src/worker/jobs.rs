use super::{
    tool::{Error::*, Result, parse, success},
    workspace::Workspace,
};
use crate::config::Config;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, SeekFrom},
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    process::{Child, Command},
    sync::{Notify, OwnedSemaphorePermit, Semaphore, watch},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

const LOG_CAP: u64 = 8 * 1024 * 1024;
const TOTAL_CAP: u64 = 64 * 1024 * 1024;
const FINISHED_CAP: usize = 32;
const RETENTION: Duration = Duration::from_secs(30 * 60);
const GRACE: Duration = Duration::from_millis(500);
const REAP_GRACE: Duration = Duration::from_millis(250);
const CLEANUP_LIMIT: Duration = Duration::from_secs(3);
const HEADER_BYTES: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exec {
    command: String,
    cwd: Option<String>,
    #[serde(default)]
    background: bool,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Status {
    job_id: String,
    cursor: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    job_id: String,
}

fn offset(value: Value) -> Result<u64> {
    match value {
        Value::String(s) if s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().map_err(|_| InvalidArguments)
        }
        v => v.as_u64().ok_or(InvalidArguments),
    }
}

pub(super) struct JobManager {
    registry: Mutex<Registry>,
    slots: Arc<Semaphore>,
    pub(super) wait: Duration,
    timeout_secs: u64,
}

#[derive(Default)]
struct Registry {
    sequence: u64,
    jobs: HashMap<String, Arc<Job>>,
    // Ordered by finish time, independently of launch order.
    finished: VecDeque<(Instant, String, u64)>,
    retained: u64,
}

impl Registry {
    fn prune(&mut self, retention: Duration) {
        while let Some((when, _, _)) = self.finished.front() {
            if when.elapsed() < retention
                && self.finished.len() <= FINISHED_CAP
                && self.retained <= TOTAL_CAP
            {
                break;
            }
            let (_, id, size) = self.finished.pop_front().unwrap();
            self.jobs.remove(&id);
            self.retained -= size;
        }
    }
}

struct Job {
    id: String,
    started: Instant,
    log: tokio::sync::Mutex<Log>,
    cancel: Notify,
    finished: watch::Sender<Option<Finish>>,
}

#[derive(Clone, Copy)]
struct Finish {
    when: Instant,
    status: &'static str,
    exit: Option<ExitStatus>,
}

impl JobManager {
    pub(super) fn new(cfg: &Config) -> Arc<Self> {
        Arc::new(Self {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(cfg.max_jobs)),
            wait: Duration::from_secs(cfg.command_wait_secs),
            timeout_secs: cfg.command_timeout_secs,
        })
    }

    pub(super) fn cleanup(&self) {
        self.registry.lock().unwrap().prune(RETENTION);
    }

    pub(super) async fn shutdown(&self) {
        let jobs: Vec<_> = {
            let registry = self.registry.lock().unwrap();
            // Serialize closing admission with spawn and registration.
            self.slots.close();
            registry.jobs.values().cloned().collect()
        };
        for job in &jobs {
            job.cancel.notify_one();
        }
        if timeout(CLEANUP_LIMIT, async {
            for job in jobs {
                job.wait().await;
            }
        })
        .await
        .is_err()
        {
            tracing::warn!("worker job cleanup timed out");
        }
    }

    fn lookup(&self, id: &str) -> Result<Arc<Job>> {
        if id.is_empty() {
            return Err(InvalidArguments);
        }
        self.registry
            .lock()
            .unwrap()
            .jobs
            .get(id)
            .cloned()
            .ok_or(UnknownJob)
    }

    pub(super) async fn execute(
        self: &Arc<Self>,
        workspace: Option<&Workspace>,
        op: &str,
        mut args: Value,
        default_limit: usize,
    ) -> Result<Value> {
        self.cleanup();
        let limit = match args
            .as_object_mut()
            .ok_or(InvalidArguments)?
            .remove("max_output_bytes")
        {
            Some(n) => n.as_u64().ok_or(InvalidArguments)?.clamp(1024, 1048576) as usize,
            None => default_limit,
        };
        match op {
            "exec_command" => {
                let args: Exec = parse(args)?;
                let background = args.background;
                let job = self.start(workspace.ok_or(NotFound)?, args)?;
                if background {
                    // Snapshot at launch, even if the runner exits immediately.
                    return Ok(job.response(None, 0, false, 0, String::new()));
                }
                let _ = timeout(self.wait, job.wait()).await;
                job.snapshot(None, limit).await
            }
            "job_status" => {
                let args: Status = parse(args)?;
                let cursor = args.cursor.map(offset).transpose()?;
                self.lookup(&args.job_id)?.snapshot(cursor, limit).await
            }
            "job_cancel" => {
                let args: Cancel = parse(args)?;
                let job = self.lookup(&args.job_id)?;
                if job.finished.borrow().is_none() {
                    job.cancel.notify_one();
                    timeout(CLEANUP_LIMIT, job.wait())
                        .await
                        .map_err(|_| Internal)?;
                }
                job.snapshot(None, limit).await
            }
            _ => Err(InvalidArguments),
        }
    }

    fn start(self: &Arc<Self>, workspace: &Workspace, args: Exec) -> Result<Arc<Job>> {
        let seconds = args.timeout_secs.unwrap_or(self.timeout_secs);
        if args.command.trim().is_empty()
            || args.command.contains('\0')
            || !(1..=1800).contains(&seconds)
        {
            return Err(InvalidArguments);
        }
        let permit = self.slots.clone().try_acquire_owned().map_err(|_| Busy)?;
        let dir = workspace.command_dir(args.cwd.as_deref().unwrap_or("."))?;
        let file = tempfile::tempfile().map_err(|_| Internal)?;
        let mut command = Command::new("/bin/bash");
        command
            .arg("-c")
            .arg(args.command)
            .env("HOME", "/tmp")
            .env("TERM", "dumb")
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("CARGO_TERM_COLOR", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        // SAFETY: the closure owns the validated descriptor. Only async-signal-safe
        // fchdir and errno access run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(dir.as_raw_fd()) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        let mut registry = self.registry.lock().unwrap();
        if self.slots.is_closed() {
            return Err(Busy);
        }
        let child = command.spawn().map_err(|_| Internal)?;
        let started = Instant::now();
        registry.sequence += 1;
        let job = Arc::new(Job {
            id: format!("job_{:02}", registry.sequence),
            started,
            log: tokio::sync::Mutex::new(Log {
                file: File::from_std(file),
                total: 0,
            }),
            cancel: Notify::new(),
            finished: watch::channel(None).0,
        });
        registry.jobs.insert(job.id.clone(), job.clone());
        tokio::spawn(self.clone().run(
            job.clone(),
            child,
            started + Duration::from_secs(seconds),
            permit,
        ));
        Ok(job)
    }

    async fn run(
        self: Arc<Self>,
        job: Arc<Job>,
        mut child: Child,
        deadline: Instant,
        permit: OwnedSemaphorePermit,
    ) {
        let pgid = child.id().unwrap() as libc::pid_t;
        let mut readers = JoinSet::new();
        readers.spawn(
            self.clone()
                .read_pipe(job.clone(), child.stdout.take().unwrap()),
        );
        readers.spawn(
            self.clone()
                .read_pipe(job.clone(), child.stderr.take().unwrap()),
        );

        // This task alone owns the child and signals its group. During grace,
        // leave the leader unreaped so its PID cannot be recycled.
        let (reason, exit) = tokio::select! {
            biased;
            _ = job.cancel.notified() => (Some("cancelled"), None),
            _ = sleep_until(deadline) => (Some("timed_out"), None),
            result = child.wait() => (None, Some(result)),
        };
        if reason.is_some() {
            signal_group(pgid, libc::SIGTERM);
            sleep(GRACE).await;
        }
        // A successful wait only accounts for the leader. Always kill remaining
        // members before draining pipes, including on ordinary shell exit.
        signal_group(pgid, libc::SIGKILL);
        let exit = match exit {
            Some(result) => result,
            None => child.wait().await,
        }
        .ok();
        let mut read_error = false;
        let drain = async {
            while let Some(result) = readers.join_next().await {
                read_error |= !matches!(result, Ok(Ok(())));
            }
        };
        // A process that explicitly left the group may still hold a pipe.
        if timeout(Duration::from_secs(1), drain).await.is_err() {
            readers.shutdown().await;
            read_error = true;
        }
        if read_error {
            tracing::warn!("command output could not be fully drained");
        }
        // Descendants may have closed both pipes before the kill. Give their
        // parent time to reap them, without waiting indefinitely for zombies.
        let _ = timeout(REAP_GRACE, async {
            // SAFETY: signal zero only probes for remaining group members.
            while unsafe { libc::kill(-pgid, 0) } == 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let status = reason.unwrap_or(if exit.is_some_and(|s| s.success()) {
            "completed"
        } else {
            "failed"
        });
        let size = job.log.lock().await.total.min(LOG_CAP);
        let mut registry = self.registry.lock().unwrap();
        let when = Instant::now();
        registry.finished.push_back((when, job.id.clone(), size));
        registry.prune(RETENTION);
        drop(permit);
        job.finished
            .send_replace(Some(Finish { when, status, exit }));
    }

    async fn read_pipe(
        self: Arc<Self>,
        job: Arc<Job>,
        mut pipe: impl AsyncRead + Unpin,
    ) -> io::Result<()> {
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = pipe.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            let mut log = job.log.lock().await;
            let before = log.total.min(LOG_CAP);
            log.append(&buf[..n]).await?;
            if before < LOG_CAP {
                let mut registry = self.registry.lock().unwrap();
                registry.retained += log.total.min(LOG_CAP) - before;
                if registry.retained > TOTAL_CAP {
                    registry.prune(RETENTION);
                }
            }
        }
    }
}

fn signal_group(pgid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: pgid is the positive PID of a child spawned with process_group(0).
    if unsafe { libc::kill(-pgid, signal) } != 0
        && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    {
        tracing::warn!("could not signal command process group");
    }
}

impl Job {
    async fn wait(&self) {
        let mut state = self.finished.subscribe();
        let _ = state.wait_for(Option::is_some).await;
    }

    async fn snapshot(&self, cursor: Option<u64>, limit: usize) -> Result<Value> {
        let mut log = self.log.lock().await;
        let finish = *self.finished.borrow();
        let dropped = log.total.saturating_sub(LOG_CAP);
        let requested = cursor.unwrap_or(dropped);
        if requested > log.total {
            return Err(InvalidArguments);
        }
        let start = requested.max(dropped);
        let budget = limit - HEADER_BYTES;
        let bytes = log.read(start, budget).await.map_err(|_| Internal)?;
        let eof = finish.is_some() && start + bytes.len() as u64 == log.total;
        drop(log);
        let (output, consumed) = decode(&bytes, budget, eof);
        Ok(self.response(
            finish,
            dropped,
            requested < dropped,
            start + consumed as u64,
            output,
        ))
    }

    fn response(
        &self,
        finish: Option<Finish>,
        dropped: u64,
        gap: bool,
        next: u64,
        output: String,
    ) -> Value {
        let status = finish.map_or("running", |f| f.status);
        let elapsed = finish
            .map_or_else(Instant::now, |f| f.when)
            .duration_since(self.started)
            .as_millis() as u64;
        let mut text = format!(
            "job_id={} status={status} elapsed_ms={elapsed} next_cursor={next} dropped_bytes={dropped}",
            self.id
        );
        let mut data = json!({
            "job_id":self.id, "status":status, "elapsed_ms":elapsed,
            "next_cursor":next.to_string(), "dropped_bytes":dropped
        });
        if let Some(finish) = finish {
            // A signal has no numeric exit code. Preserve that distinction.
            data["exit_code"] = json!(finish.exit.and_then(|s| s.code()));
            text.push_str(&format!(" exit_code={}", data["exit_code"]));
            if let Some(signal) = finish.exit.and_then(|s| s.signal()) {
                data["signal"] = json!(signal);
                text.push_str(&format!(" signal={signal}"));
            }
        }
        if gap {
            data["gap"] = json!(true);
            text.push_str(" gap=true");
        }
        text.push('\n');
        debug_assert!(text.len() <= HEADER_BYTES);
        text.push_str(&output);
        data["output"] = Value::String(output);
        success(text, data)
    }
}

// Absolute stream offsets map to a circular file. A read or write can wrap
// at most once, and neither truncation nor polling shifts existing cursors.
struct Log {
    file: File,
    total: u64,
}

impl Log {
    async fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let offset = self.total % LOG_CAP;
        let first = bytes.len().min((LOG_CAP - offset) as usize);
        self.file.seek(SeekFrom::Start(offset)).await?;
        self.file.write_all(&bytes[..first]).await?;
        if first < bytes.len() {
            self.file.rewind().await?;
            self.file.write_all(&bytes[first..]).await?;
        }
        self.file.flush().await?;
        self.total += bytes.len() as u64;
        Ok(())
    }

    async fn read(&mut self, start: u64, budget: usize) -> io::Result<Vec<u8>> {
        let len = (self.total - start).min(budget as u64) as usize;
        let mut bytes = vec![0; len];
        if len > 0 {
            let offset = start % LOG_CAP;
            let first = len.min((LOG_CAP - offset) as usize);
            self.file.seek(SeekFrom::Start(offset)).await?;
            self.file.read_exact(&mut bytes[..first]).await?;
            if first < len {
                self.file.rewind().await?;
                self.file.read_exact(&mut bytes[first..]).await?;
            }
        }
        Ok(bytes)
    }
}

// Invalid sequences expand to U+FFFD. Account for rendered and source bytes
// separately and defer an incomplete final scalar until more data or EOF.
fn decode(bytes: &[u8], budget: usize, eof: bool) -> (String, usize) {
    let mut output = String::with_capacity(bytes.len());
    let mut used = 0;
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        let take = valid.floor_char_boundary((budget - output.len()).min(valid.len()));
        output.push_str(&valid[..take]);
        used += take;
        let bad = chunk.invalid();
        if take < valid.len()
            || bad.is_empty()
            || output.len() + char::REPLACEMENT_CHARACTER.len_utf8() > budget
        {
            break;
        }
        if !eof
            && used + bad.len() == bytes.len()
            && std::str::from_utf8(bad).is_err_and(|e| e.error_len().is_none())
        {
            break;
        }
        output.push(char::REPLACEMENT_CHARACTER);
        used += bad.len();
    }
    (output, used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn retention_drops_anonymous_log_and_expires_id() {
        let manager = Arc::new(JobManager {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(1)),
            wait: Duration::from_secs(1),
            timeout_secs: 2,
        });
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let job = manager
            .start(&ws, parse(json!({"command":"printf abc"})).unwrap())
            .unwrap();
        job.wait().await;
        let id = job.id.clone();
        let weak = Arc::downgrade(&job);
        // tempfile() unlinks at creation. The job holds the only file handle.
        let meta = job.log.lock().await.file.metadata().await.unwrap();
        assert_eq!(meta.nlink(), 0);
        assert_eq!(meta.len(), 3);
        drop(job);
        manager.cleanup();
        assert!(manager.lookup(&id).is_ok());
        sleep(Duration::from_millis(5)).await;
        manager
            .registry
            .lock()
            .unwrap()
            .prune(Duration::from_millis(1));
        assert!(matches!(manager.lookup(&id), Err(UnknownJob)));
        assert_eq!(manager.registry.lock().unwrap().retained, 0);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn retention_evicts_oldest_finished_first_under_both_caps() {
        for (size, keep) in [(0, FINISHED_CAP), (LOG_CAP, (TOTAL_CAP / LOG_CAP) as usize)] {
            let mut registry = Registry::default();
            for n in 0..keep + 2 {
                registry
                    .finished
                    .push_back((Instant::now(), n.to_string(), size));
                registry.retained += size;
            }
            registry.prune(RETENTION);
            assert_eq!(registry.finished.len(), keep);
            assert_eq!(registry.finished.front().unwrap().1, "2");
            assert_eq!(registry.retained, keep as u64 * size);
        }
    }
}
