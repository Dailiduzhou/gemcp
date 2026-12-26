use super::{
    tool::{Error::*, Result, output_budget, parse, success},
    workspace::Workspace,
};
use crate::config::JobLimits;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::{fs::FileExt, process::ExitStatusExt},
    },
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::{OwnedSemaphorePermit, Semaphore, watch},
    task::{JoinSet, spawn_blocking},
    time::{Instant, sleep, sleep_until, timeout},
};

const LOG_CAP: u64 = 8 * 1024 * 1024;
const TOTAL_CAP: u64 = 64 * 1024 * 1024;
const LOG_SLOTS: usize = (TOTAL_CAP / LOG_CAP) as usize;
const FINISHED_CAP: usize = 32;
const RETENTION: Duration = Duration::from_secs(30 * 60);
const GRACE: Duration = Duration::from_millis(500);
const REAP_GRACE: Duration = Duration::from_millis(250);
const CLEANUP_LIMIT: Duration = Duration::from_secs(3);
const HEADER_BYTES: usize = 320;
const MAX_WAIT: Duration = super::REQUEST_DEADLINE.saturating_sub(Duration::from_secs(5));

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exec {
    command: String,
    cwd: Option<String>,
    #[serde(default)]
    background: bool,
    timeout_secs: Option<u64>,
    wait_budget_ms: Option<u64>,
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
    log_slots: Arc<Semaphore>,
    instance: u64,
    wait: Duration,
    timeout_secs: u64,
}

#[derive(Default)]
struct Registry {
    quarantined: bool,
    sequence: u64,
    jobs: HashMap<String, Arc<Job>>,
    // Ordered by finish time, independently of launch order.
    finished: VecDeque<(Instant, String)>,
}

impl Registry {
    fn evict_oldest(&mut self) {
        if let Some((_, id)) = self.finished.pop_front() {
            self.jobs.remove(&id);
        }
    }

    fn prune(&mut self, retention: Duration) {
        while let Some((when, _)) = self.finished.front()
            && (when.elapsed() >= retention || self.finished.len() > FINISHED_CAP)
        {
            self.evict_oldest();
        }
    }

    fn cancel_all(&self) {
        for job in self.jobs.values() {
            if job.finished.borrow().is_none() {
                job.cancel.send_replace(true);
            }
        }
    }
}

struct Job {
    id: String,
    started: Instant,
    log: Mutex<Log>,
    // Held until the file closes, including any in-flight snapshot after eviction.
    _reservation: OwnedSemaphorePermit,
    cancel: watch::Sender<bool>,
    finished: watch::Sender<Option<Finish>>,
}

#[derive(Clone, Copy)]
struct Finish {
    when: Instant,
    status: &'static str,
    exit: Option<ExitStatus>,
}

enum Stop {
    Cancelled,
    TimedOut,
    Exited,
    WaitError(io::Error),
}

impl JobManager {
    pub(super) fn new(limits: &JobLimits) -> Arc<Self> {
        Self::with_limits(limits.max_jobs, limits.wait_secs, limits.timeout_secs)
    }

    fn with_limits(max_jobs: usize, wait_secs: u64, timeout_secs: u64) -> Arc<Self> {
        Arc::new(Self {
            registry: Mutex::default(),
            slots: Arc::new(Semaphore::new(max_jobs)),
            log_slots: Arc::new(Semaphore::new(LOG_SLOTS)),
            instance: rand::random(),
            wait: Duration::from_secs(wait_secs).min(MAX_WAIT),
            timeout_secs,
        })
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn cleanup(&self) {
        self.registry().prune(RETENTION);
    }

    pub(super) fn quarantine(&self) {
        let mut registry = self.registry();
        registry.quarantined = true;
        registry.cancel_all();
    }

    pub(super) fn recover(&self) {
        self.registry().quarantined = false;
    }

    pub(super) async fn shutdown(&self) {
        let jobs: Vec<_> = {
            let registry = self.registry();
            // Serialize closing admission with spawn and registration.
            self.slots.close();
            registry.cancel_all();
            registry.jobs.values().cloned().collect()
        };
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
        self.registry().jobs.get(id).cloned().ok_or(UnknownJob)
    }

    pub(super) async fn execute(
        self: &Arc<Self>,
        workspace: Option<&Workspace>,
        op: &str,
        mut args: Value,
        default_limit: usize,
    ) -> Result<Value> {
        self.cleanup();
        let limit = output_budget(&mut args, default_limit)?;
        match op {
            "exec_command" => {
                let args: Exec = parse(args)?;
                let budget = args.wait_budget_ms.unwrap_or(60_000);
                if budget > 60_000 {
                    return Err(InvalidArguments);
                }
                let wait = self.wait.min(Duration::from_millis(budget));
                let immediate = args.background || wait.is_zero();
                let job = self.start(workspace.ok_or(NotFound)?, args)?;
                if immediate {
                    // Snapshot at launch, even if the runner exits immediately.
                    return Ok(job.response(None, 0, false, 0, String::new(), false));
                }
                let _ = timeout(wait, job.wait()).await;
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
                    job.cancel.send_replace(true);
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
        let permit = {
            let registry = self.registry();
            if registry.quarantined {
                return Err(Quarantined);
            }
            self.slots.clone().try_acquire_owned().map_err(|_| Busy)?
        };
        let dir = workspace.command_dir(args.cwd.as_deref().unwrap_or("."))?;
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
        let mut registry = self.registry();
        if registry.quarantined {
            return Err(Quarantined);
        }
        if self.slots.is_closed() {
            return Err(Busy);
        }
        // Reserve a full circular log before creating the file or spawning.
        // An in-flight snapshot may keep an evicted file open, so check actual
        // reservations after each eviction rather than counting registry entries.
        while self.log_slots.available_permits() == 0 && !registry.finished.is_empty() {
            registry.evict_oldest();
        }
        let reservation = self
            .log_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| Busy)?;
        let file = tempfile::tempfile().map_err(|_| Internal)?;
        registry.sequence = registry.sequence.checked_add(1).ok_or(Internal)?;
        let child = command.spawn().map_err(|_| Internal)?;
        let pgid = child
            .id()
            .and_then(|id| libc::pid_t::try_from(id).ok())
            .filter(|&pid| pid > 0)
            .ok_or(Internal)?;
        let started = Instant::now();
        let job = Arc::new(Job {
            id: format!("job_{:016x}_{:02}", self.instance, registry.sequence),
            started,
            log: Mutex::new(Log {
                file,
                total: 0,
                dropped: 0,
                failed: false,
            }),
            _reservation: reservation,
            cancel: watch::channel(false).0,
            finished: watch::channel(None).0,
        });
        registry.jobs.insert(job.id.clone(), job.clone());
        tokio::spawn(self.clone().run(
            job.clone(),
            child,
            pgid,
            started + Duration::from_secs(seconds),
            permit,
        ));
        Ok(job)
    }

    async fn run(
        self: Arc<Self>,
        job: Arc<Job>,
        mut child: Child,
        pgid: libc::pid_t,
        deadline: Instant,
        permit: OwnedSemaphorePermit,
    ) {
        let mut readers = JoinSet::new();
        if let Some(stdout) = child.stdout.take() {
            readers.spawn(job.clone().read_pipe(stdout));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.spawn(job.clone().read_pipe(stderr));
        }

        // Keep the leader unreaped through the last group signal, even on
        // normal exit. Its PID pins the group ID throughout the grace period.
        let mut cancel = job.cancel.subscribe();
        let reason = tokio::select! {
            biased;
            _ = cancel.wait_for(|cancelled| *cancelled) => Stop::Cancelled,
            _ = sleep_until(deadline) => Stop::TimedOut,
            observed = observe_exit(pgid) => observed.map_or_else(Stop::WaitError, |_| Stop::Exited),
        };
        let still_owned = match &reason {
            Stop::Cancelled | Stop::TimedOut => {
                signal_group(pgid, libc::SIGTERM);
                sleep(GRACE).await;
                true
            }
            Stop::Exited => true,
            Stop::WaitError(error) => {
                tracing::warn!("could not observe command exit");
                error.raw_os_error() != Some(libc::ECHILD)
            }
        };
        if still_owned {
            signal_group(pgid, libc::SIGKILL);
        }
        let exit = child.wait().await.ok();
        job.drain_readers(readers, Duration::from_secs(1)).await;
        // Descendants may have closed both pipes before the kill. Give their
        // parent time to reap them, without waiting indefinitely for zombies.
        let _ = timeout(REAP_GRACE, async {
            // SAFETY: signal zero only probes for remaining group members.
            while unsafe { libc::kill(-pgid, 0) } == 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let mut registry = self.registry();
        // A quarantine can also arrive while the runner is draining pipes.
        let status = if *job.cancel.borrow() {
            "cancelled"
        } else if matches!(reason, Stop::TimedOut) {
            "timed_out"
        } else if matches!(reason, Stop::Exited) && exit.is_some_and(|s| s.success()) {
            "completed"
        } else {
            "failed"
        };
        let when = Instant::now();
        registry.finished.push_back((when, job.id.clone()));
        registry.prune(RETENTION);
        drop(permit);
        job.finished
            .send_replace(Some(Finish { when, status, exit }));
    }
}

fn exited(pid: libc::pid_t) -> io::Result<bool> {
    let id = libc::id_t::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?;
    loop {
        // SAFETY: zero initialization also covers WNOHANG with no state change.
        // waitid writes to this local siginfo and WNOWAIT leaves reaping to Tokio.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // SAFETY: a successful P_PID wait returns child information or zero.
        return Ok(unsafe { info.si_pid() } == pid);
    }
}

async fn observe_exit(pid: libc::pid_t) -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    // Subscribe before checking so a concurrent exit cannot be missed.
    let mut changes = signal(SignalKind::child()).ok();
    while !exited(pid)? {
        if let Some(stream) = &mut changes {
            if stream.recv().await.is_none() {
                changes = None;
            }
        } else {
            sleep(Duration::from_millis(10)).await;
        }
    }
    Ok(())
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
    async fn drain_readers(&self, mut readers: JoinSet<io::Result<()>>, budget: Duration) {
        let mut read_error = false;
        let drain = async {
            while let Some(result) = readers.join_next().await {
                read_error |= !matches!(result, Ok(Ok(())));
            }
        };
        // A process that explicitly left the group may still hold a pipe.
        if timeout(budget, drain).await.is_err() {
            readers.shutdown().await;
            read_error = true;
        }
        if read_error {
            self.log.lock().unwrap_or_else(|e| e.into_inner()).failed = true;
            tracing::warn!("command output could not be fully drained");
        }
    }

    async fn read_pipe(self: Arc<Self>, mut pipe: impl AsyncRead + Unpin) -> io::Result<()> {
        let mut buf = vec![0; 64 * 1024];
        loop {
            let n = pipe.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            let job = self.clone();
            // Keep the file and its reservation together even if this reader
            // is aborted while a blocking file operation is outstanding.
            let (buffer, failed) = spawn_blocking(move || {
                let mut log = job.log.lock().unwrap_or_else(|e| e.into_inner());
                if !log.failed && log.append(&buf[..n]).is_err() {
                    log.failed = true;
                    tracing::warn!("command log capture failed");
                }
                (buf, log.failed)
            })
            .await?;
            buf = buffer;
            if failed {
                // Closing the pipe on a storage error could SIGPIPE the child.
                while pipe.read(&mut buf).await? != 0 {}
                return Ok(());
            }
        }
    }

    async fn wait(&self) {
        let mut state = self.finished.subscribe();
        let _ = state.wait_for(Option::is_some).await;
    }

    async fn snapshot(self: &Arc<Self>, cursor: Option<u64>, limit: usize) -> Result<Value> {
        let job = self.clone();
        spawn_blocking(move || job.read_snapshot(cursor, limit))
            .await
            .map_err(|_| Internal)?
    }

    fn read_snapshot(&self, cursor: Option<u64>, limit: usize) -> Result<Value> {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let finish = *self.finished.borrow();
        let requested = cursor.unwrap_or(log.dropped);
        if requested > log.total {
            return Err(InvalidArguments);
        }
        let budget = limit.saturating_sub(HEADER_BYTES);
        let bytes = match log.read(requested.max(log.dropped), budget) {
            Ok(bytes) => bytes,
            Err(_) if log.failed => {
                log.dropped = log.total;
                Vec::new()
            }
            Err(_) => return Err(Internal),
        };
        let dropped = log.dropped;
        let start = requested.max(dropped);
        let failed = log.failed;
        let eof = finish.is_some() && start + bytes.len() as u64 == log.total;
        drop(log);
        // Mirror the gateway's structured limit. Reserve 1 KiB for fixed keys,
        // job ID, status and numeric fields. At the maximum limit this also
        // leaves 2 KiB for headers and framing around the two copies of output.
        let json_budget = limit.saturating_mul(2).max(16 * 1024) - 1024;
        let (output, consumed) = decode(&bytes, budget, json_budget, eof);
        Ok(self.response(
            finish,
            dropped,
            requested < dropped,
            start + consumed as u64,
            output,
            failed,
        ))
    }

    fn response(
        &self,
        finish: Option<Finish>,
        dropped: u64,
        gap: bool,
        next: u64,
        output: String,
        log_error: bool,
    ) -> Value {
        let status = finish.map_or("running", |f| f.status);
        let elapsed = finish
            .map_or_else(Instant::now, |f| f.when)
            .duration_since(self.started)
            .as_millis();
        let elapsed = u64::try_from(elapsed).unwrap_or(u64::MAX);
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
        if log_error {
            data["log_error"] = json!(true);
            text.push_str("[log capture failed: some output was not retained]\n");
        }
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
    dropped: u64,
    failed: bool,
}

// Bound the stream distance by the in-memory buffer, even on narrow targets.
fn bounded_len(distance: u64, limit: usize) -> usize {
    usize::try_from(distance).unwrap_or(limit).min(limit)
}

impl Log {
    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let offset = self.total % LOG_CAP;
        let first = bounded_len(LOG_CAP - offset, bytes.len());
        let end = self.total + bytes.len() as u64;
        // Even a failed write can have partially overwritten old ring data.
        self.dropped = end.saturating_sub(LOG_CAP);
        self.file.write_all_at(&bytes[..first], offset)?;
        if first < bytes.len() {
            self.file.write_all_at(&bytes[first..], 0)?;
        }
        self.total = end;
        Ok(())
    }

    fn read(&self, start: u64, budget: usize) -> io::Result<Vec<u8>> {
        let len = bounded_len(self.total - start, budget);
        let mut bytes = vec![0; len];
        if len > 0 {
            let offset = start % LOG_CAP;
            let first = bounded_len(LOG_CAP - offset, len);
            self.file.read_exact_at(&mut bytes[..first], offset)?;
            if first < len {
                self.file.read_exact_at(&mut bytes[first..], 0)?;
            }
        }
        Ok(bytes)
    }
}

// Invalid sequences expand to U+FFFD. Account for rendered and source bytes
// separately and defer an incomplete final scalar until more data or EOF.
fn decode(bytes: &[u8], budget: usize, mut json_budget: usize, eof: bool) -> (String, usize) {
    let mut output = String::with_capacity(bytes.len());
    let mut used = 0;
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            let escaped = match ch {
                '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
                '\x00'..='\x1f' => 6,
                _ => ch.len_utf8(),
            };
            if escaped > json_budget || output.len() + ch.len_utf8() > budget {
                return (output, used);
            }
            output.push(ch);
            used += ch.len_utf8();
            json_budget -= escaped;
        }
        let bad = chunk.invalid();
        let replacement = char::REPLACEMENT_CHARACTER.len_utf8();
        if bad.is_empty() || output.len() + replacement > budget || replacement > json_budget {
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
        json_budget -= replacement;
    }
    (output, used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[tokio::test]
    async fn escaped_log_pages_fit_both_budgets_and_advance_by_source_bytes() {
        let manager = JobManager::with_limits(1, 1, 2);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let job = manager
            .start(&ws, parse(json!({"command":"true"})).unwrap())
            .unwrap();
        job.wait().await;
        let mut bytes = vec![1; 24_000];
        bytes.extend_from_slice(&b"\"\\\n\r\t\x08\x0c".repeat(3200));
        bytes.extend_from_slice(&"界🦀".repeat(3000).into_bytes());
        bytes.extend_from_slice(&b"\xff\xe2\x82a".repeat(3000));
        bytes.extend_from_slice(b"\xf0\x9f");
        job.log.lock().unwrap().append(&bytes).unwrap();
        for limit in [1024, 8192, 32_768] {
            let mut cursor = 0;
            let mut assembled = String::new();
            while cursor < bytes.len() {
                let page = job.read_snapshot(Some(cursor as u64), limit).unwrap();
                let data = &page["structured"];
                assert!(page["text"].as_str().unwrap().len() <= limit);
                assert!(serde_json::to_vec(data).unwrap().len() <= (limit * 2).max(16 * 1024));
                let next = data["next_cursor"]
                    .as_str()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                assert!(next > cursor && next <= bytes.len());
                let output = data["output"].as_str().unwrap();
                assert_eq!(output, String::from_utf8_lossy(&bytes[cursor..next]));
                assembled.push_str(output);
                cursor = next;
            }
            assert_eq!(assembled, String::from_utf8_lossy(&bytes));
        }
    }

    #[tokio::test]
    async fn maximum_escaped_log_page_fits_worker_frame() {
        let manager = JobManager::with_limits(1, 1, 2);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let job = manager
            .start(&ws, parse(json!({"command":"true"})).unwrap())
            .unwrap();
        job.wait().await;
        let limit = crate::config::MAX_OUTPUT_BYTES;
        job.log.lock().unwrap().append(&vec![1; limit]).unwrap();
        let page = job.read_snapshot(None, limit).unwrap();
        assert!(serde_json::to_vec(&page["structured"]).unwrap().len() <= limit * 2);
        let reply = crate::protocol::Response::success("x".repeat(64), page);
        assert!(serde_json::to_vec(&reply).unwrap().len() <= crate::protocol::MAX_FRAME_BYTES);
    }

    #[tokio::test]
    async fn retention_drops_anonymous_log_and_expires_id() {
        let manager = JobManager::with_limits(1, 1, 2);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let job = manager
            .start(&ws, parse(json!({"command":"printf abc"})).unwrap())
            .unwrap();
        job.wait().await;
        let id = job.id.clone();
        let weak = Arc::downgrade(&job);
        // tempfile() unlinks at creation. The job holds the only file handle.
        let meta = job.log.lock().unwrap().file.metadata().unwrap();
        assert_eq!(meta.nlink(), 0);
        assert_eq!(meta.len(), 3);
        drop(job);
        manager.cleanup();
        assert!(manager.lookup(&id).is_ok());
        manager.registry().prune(Duration::ZERO);
        assert!(matches!(manager.lookup(&id), Err(UnknownJob)));
        assert_eq!(manager.log_slots.available_permits(), LOG_SLOTS);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn retention_evicts_oldest_finished_first() {
        let mut registry = Registry::default();
        for n in 0..FINISHED_CAP + 2 {
            registry.finished.push_back((Instant::now(), n.to_string()));
        }
        registry.prune(RETENTION);
        assert_eq!(registry.finished.len(), FINISHED_CAP);
        assert_eq!(registry.finished.front().unwrap().1, "2");
    }

    #[tokio::test]
    async fn admission_evicts_before_writing_and_counts_open_readers() {
        let manager = JobManager::with_limits(1, 1, 2);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let start = || manager.start(&ws, parse(json!({"command":"printf x"})).unwrap());
        let mut ids = Vec::new();
        for _ in 0..LOG_SLOTS {
            let job = start().unwrap();
            job.wait().await;
            ids.push(job.id.clone());
        }
        assert_eq!(manager.log_slots.available_permits(), 0);
        let oldest = manager.lookup(&ids[0]).unwrap();
        assert_eq!(
            oldest.log.lock().unwrap().file.metadata().unwrap().nlink(),
            0
        );
        let weak = Arc::downgrade(&oldest);
        drop(oldest);
        let next = start().unwrap();
        assert!(weak.upgrade().is_none());
        assert!(matches!(manager.lookup(&ids[0]), Err(UnknownJob)));
        assert_eq!(manager.registry().jobs.len(), LOG_SLOTS);
        next.wait().await;

        let reader = manager.lookup(&ids[1]).unwrap();
        let running = start().unwrap();
        assert!(matches!(manager.lookup(&ids[1]), Err(UnknownJob)));
        assert!(matches!(manager.lookup(&ids[2]), Err(UnknownJob)));
        assert!(manager.lookup(&ids[3]).is_ok());
        assert_eq!(manager.log_slots.available_permits(), 0);
        assert_eq!(
            reader.snapshot(None, 1024).await.unwrap()["structured"]["output"],
            "x"
        );
        drop(reader);
        assert_eq!(manager.log_slots.available_permits(), 1);
        running.wait().await;
    }

    #[tokio::test]
    async fn incomplete_drain_preserves_output_and_exit_code() {
        let manager = JobManager::with_limits(1, 1, 3);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        for fault in ["read", "panic", "timeout"] {
            let job = manager
                .start(
                    &ws,
                    parse(json!({"command":"printf kept; exit 37"})).unwrap(),
                )
                .unwrap();
            job.wait().await;
            let mut readers = JoinSet::new();
            match fault {
                "read" => readers.spawn(
                    job.clone().read_pipe(
                        tokio_test::io::Builder::new()
                            .read_error(io::ErrorKind::BrokenPipe.into())
                            .build(),
                    ),
                ),
                "panic" => readers.spawn(async { panic!("reader failed") }),
                _ => readers.spawn(std::future::pending()),
            };
            job.drain_readers(readers, Duration::from_millis(50)).await;
            let response = job.snapshot(None, 1024).await.unwrap();
            let data = &response["structured"];
            assert_eq!(data["log_error"], true);
            assert_eq!(data["output"], "kept");
            assert_eq!(data["exit_code"], 37);
            assert!(
                response["text"]
                    .as_str()
                    .unwrap()
                    .contains("log capture failed")
            );
        }
    }

    #[tokio::test]
    async fn log_failure_drains_both_pipes_and_reports_loss() {
        let manager = JobManager::with_limits(1, 1, 3);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let command = "while [ ! -f go ]; do sleep 0.01; done; \
                       head -c 524288 /dev/zero && head -c 524288 /dev/zero >&2";
        let job = manager
            .start(&ws, parse(json!({"command":command})).unwrap())
            .unwrap();
        let backing = tempfile::NamedTempFile::new().unwrap();
        job.log.lock().unwrap().file = File::open(backing.path()).unwrap();
        std::fs::write(dir.path().join("go"), "").unwrap();
        job.wait().await;
        let response = job.snapshot(None, 1024).await.unwrap();
        assert_eq!(response["structured"]["status"], "completed");
        assert_eq!(response["structured"]["log_error"], true);
        assert_eq!(response["structured"]["next_cursor"], "0");
        assert!(
            response["text"]
                .as_str()
                .unwrap()
                .contains("log capture failed")
        );
    }

    #[test]
    fn foreground_wait_leaves_room_for_a_response_without_a_gateway_budget() {
        assert_eq!(
            JobManager::with_limits(1, 60, 2).wait,
            Duration::from_secs(20)
        );
    }

    #[tokio::test]
    async fn quarantine_gates_admission_and_shutdown_is_permanent() {
        let manager = JobManager::with_limits(1, 1, 2);
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let start = || manager.start(&ws, parse(json!({"command":"true"})).unwrap());
        // Fail and recover before the runner even subscribes to cancellation.
        let job = manager
            .start(&ws, parse(json!({"command":"sleep 5"})).unwrap())
            .unwrap();
        manager.quarantine();
        assert!(matches!(start(), Err(Quarantined)));
        manager.recover();
        timeout(Duration::from_secs(2), job.wait()).await.unwrap();
        assert_eq!(job.finished.borrow().unwrap().status, "cancelled");
        start().unwrap().wait().await;
        manager.shutdown().await;
        manager.recover();
        assert!(matches!(start(), Err(Busy)));
    }

    #[tokio::test]
    async fn observing_exit_leaves_leader_waitable() {
        let mut child = Command::new("/bin/bash")
            .args(["-c", "exit 17"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap() as libc::pid_t;
        timeout(Duration::from_secs(2), observe_exit(pid))
            .await
            .unwrap()
            .unwrap();
        assert!(exited(pid).unwrap());
        assert_eq!(child.wait().await.unwrap().code(), Some(17));
    }
}
