use super::{
    WorkerState,
    tool::{
        Error::{self, *},
        Result, output_budget, parse, success,
    },
    workspace::{Target, Workspace, excluded, git_directory, git_file, relative},
};
use crate::protocol::truncate_text;
use globset::{Glob, GlobSet, GlobSetBuilder};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fmt::{self, Write as _},
    fs::{self, File},
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, sync::Semaphore, time::timeout};

pub(super) async fn execute(state: Arc<WorkerState>, op: String, mut args: Value) -> Value {
    let limit = match output_budget(&mut args, state.max_output_bytes) {
        Ok(limit) => limit,
        Err(error) => return error.response(),
    };
    if op == "workspace_snapshot" {
        return snapshot(state, args, limit)
            .await
            .unwrap_or_else(Error::response);
    }
    // Serialize mutations through the final rename, even if a client disconnects.
    let guard = if matches!(op.as_str(), "write_file" | "edit_file") {
        Some(state.writes.clone().lock_owned().await)
    } else {
        None
    };
    blocking(state.file_slots.clone(), move || {
        let _guard = guard;
        let ws = state.workspace.as_ref().ok_or(NotFound)?;
        match op.as_str() {
            "list_files" => list(ws, parse(args)?, limit),
            "search_code" => search(ws, parse(args)?, limit),
            "read_files" => read_files(ws, parse(args)?, limit),
            "write_file" => write_file(ws, parse(args)?, limit),
            "edit_file" => edit_file(ws, parse(args)?, limit),
            _ => Err(Internal),
        }
    })
    .await
    .unwrap_or_else(Error::response)
}

async fn blocking<T: Send + 'static>(
    slots: Arc<Semaphore>,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = slots.acquire_owned().await.map_err(|_| Internal)?;
    tokio::task::spawn_blocking(move || {
        // Dropping a timed-out request cannot cancel an active blocking task.
        // Keep its slot until the task actually exits.
        let _permit = permit;
        work()
    })
    .await
    .unwrap_or(Err(Internal))
}

const NOTICE: &str = "[truncated]";
fn root() -> String {
    ".".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    #[serde(default = "root")]
    path: String,
    glob: Option<String>,
    limit: Option<usize>,
}

fn compile_glob(pattern: &str) -> Result<GlobSet> {
    let glob = Glob::new(pattern).map_err(|_| InvalidArguments)?;
    GlobSetBuilder::new()
        .add(glob)
        .build()
        .map_err(|_| InvalidArguments)
}

#[test]
fn glob_compilation_is_fallible() {
    assert!(compile_glob("*.rs").unwrap().is_match("lib.rs"));
    assert!(
        compile_glob("src/**/*.rs")
            .unwrap()
            .is_match("src/sub/lib.rs")
    );
    assert_eq!(compile_glob("[").unwrap_err(), InvalidArguments);
    // Force the regex strategy and exceed globset's NFA size limit.
    assert_eq!(
        compile_glob(&"?".repeat(400_000)).unwrap_err(),
        InvalidArguments
    );
}

fn list(ws: &Workspace, args: List, budget: usize) -> Result<Value> {
    let limit = args.limit.unwrap_or(200);
    if !(1..=1000).contains(&limit) {
        return Err(InvalidArguments);
    }
    let glob = args.glob.as_deref().map(compile_glob).transpose()?;
    let path = relative(&args.path)?;
    if !ws.traversal(&path)? {
        return Err(InvalidArguments);
    }
    let mut text = String::new();
    let mut entries = vec![];
    let truncated = ws.walk(&path, |name| {
        if glob.as_ref().is_some_and(|g| !g.is_match(name)) {
            return true;
        }
        if entries.len() == limit || text.len() + name.len() + 1 + NOTICE.len() > budget {
            return false;
        }
        text.push_str(name);
        text.push('\n');
        entries.push(name.to_owned());
        true
    })?;
    if truncated {
        text.push_str(NOTICE);
    }
    Ok(success(
        text,
        json!({"entries":entries,"truncated":truncated,"limit":limit}),
    ))
}

const SAMPLE: usize = 8192;
fn binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(SAMPLE)];
    sample.contains(&0)
        || std::str::from_utf8(sample).is_err_and(|err| {
            // A multi-byte scalar can straddle the sample boundary.
            err.error_len().is_some()
                || std::str::from_utf8(&bytes[err.valid_up_to()..])
                    .is_err_and(|tail| tail.valid_up_to() == 0)
        })
}

fn read_capped(target: &Target, max: usize) -> Result<Vec<u8>> {
    let file = target.open(libc::O_RDONLY)?;
    let len = usize::try_from(file.metadata()?.len()).map_err(|_| TooLarge)?;
    if len > max {
        return Err(TooLarge);
    }
    // Recheck the bound while reading in case the file grows after stat.
    let mut data = Vec::with_capacity(len);
    file.take(max as u64 + 1).read_to_end(&mut data)?;
    if data.len() > max {
        return Err(TooLarge);
    }
    Ok(data)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
    #[serde(default = "root")]
    path: String,
    #[serde(default)]
    regex: bool,
    #[serde(default)]
    context_lines: usize,
}

fn search(ws: &Workspace, args: Search, limit: usize) -> Result<Value> {
    search_bounded(ws, args, limit, 5_000)
}

fn search_bounded(ws: &Workspace, args: Search, limit: usize, max_files: usize) -> Result<Value> {
    let context = args.context_lines;
    if args.query.is_empty() || context > 5 {
        return Err(InvalidArguments);
    }
    let regex = if args.regex {
        Some(
            RegexBuilder::new(&args.query)
                .size_limit(1024 * 1024)
                .build()
                .map_err(|_| InvalidRegex)?,
        )
    } else {
        None
    };
    let path = relative(&args.path)?;
    let directory = ws.traversal(&path)?;
    let mut text = String::new();
    let mut matches = vec![];
    let mut match_budget = limit - 2; // JSON array brackets
    let mut files_scanned = 0;
    let mut files_skipped = 0;
    let mut oversized = 0;
    let mut scan = |name: &str| {
        const MAX: usize = 2 * 1024 * 1024;
        // Skipped files cost an open too. Stop walking as soon as we hit the cap.
        let keep_scanning = files_scanned + files_skipped + 1 < max_files;
        let data = match ws.target(name, false).and_then(|t| read_capped(&t, MAX)) {
            Ok(data) if !binary(&data) => data,
            Err(TooLarge) => {
                files_skipped += 1;
                oversized += 1;
                return keep_scanning;
            }
            _ => {
                files_skipped += 1;
                return keep_scanning;
            }
        };
        files_scanned += 1;
        let content = String::from_utf8_lossy(&data);
        let mut pending = std::collections::VecDeque::with_capacity(context + 1);
        let mut through = 0;
        for (i, line) in content.lines().enumerate() {
            let hit = match &regex {
                Some(re) => re.is_match(line),
                None => line.contains(&args.query),
            };
            if hit {
                through = i + context + 1;
            }
            pending.push_back((i, line));
            if i >= through {
                if pending.len() > context {
                    pending.pop_front();
                }
                continue;
            }
            for (j, row) in pending.drain(..) {
                let number = j + 1;
                let matched = hit && j == i;
                let sep = if matched { ':' } else { '-' };
                let prefix = format!("{name}{sep}{number}{sep} ");
                let remaining = limit.saturating_sub(text.len() + prefix.len() + 1 + NOTICE.len());
                if remaining == 0 {
                    return false;
                }
                let mut end = row.floor_char_boundary(remaining.min(row.len()));
                if matched {
                    // Short lines can fill the JSON array before the text.
                    let mut item = json!({"path":name,"line":number,"text":&row[..end]});
                    loop {
                        let size = item.to_string().len() + usize::from(!matches.is_empty());
                        if size <= match_budget {
                            match_budget -= size;
                            matches.push(item);
                            break;
                        }
                        if end == 0 || !matches.is_empty() {
                            return false;
                        }
                        end = row.floor_char_boundary(end / 2);
                        item["text"] = json!(&row[..end]);
                    }
                }
                text.push_str(&prefix);
                text.push_str(&row[..end]);
                text.push('\n');
                if end < row.len() {
                    return false;
                }
            }
        }
        keep_scanning
    };
    let mut truncated = if directory {
        ws.walk(&path, &mut scan)?
    } else if path
        .rsplit_once('/')
        .is_some_and(|(p, _)| p.split('/').any(excluded))
    {
        files_skipped += 1;
        false
    } else {
        !scan(&path)
    };
    if truncated {
        text.push_str(NOTICE);
    }
    if oversized > 0 {
        text.push_str(&format!("\n[files over 2 MiB skipped: {oversized}]"));
        truncated |= truncate_text(&mut text, limit);
    }
    Ok(success(
        text,
        json!({"matches":matches,"truncated":truncated,"files_scanned":files_scanned,"files_skipped":files_skipped}),
    ))
}

fn hash(bytes: &[u8]) -> String {
    hex_digest(&Sha256::digest(bytes))
}

fn hash_exact(reader: impl Read, expected_len: u64) -> Result<String> {
    let mut input = reader.take(expected_len);
    let mut sha = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    while input.limit() > 0 {
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Err(Conflict);
        }
        sha.update(&buf[..n]);
    }
    Ok(hex_digest(&sha.finalize()))
}

#[test]
fn append_hash_stops_at_snapshot_and_rejects_short_reads() {
    assert_eq!(
        hash_exact(io::repeat(42), 65537).unwrap(),
        hash(&vec![42; 65537])
    );
    assert_eq!(hash_exact(&b"abc"[..], 4), Err(Conflict));
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut digest = String::from("sha256:");
    // Formatting an integer into a String cannot return fmt::Error.
    for byte in bytes {
        write!(digest, "{byte:02x}").unwrap();
    }
    digest
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFiles {
    files: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    path: String,
    #[serde(default = "first")]
    start_line: usize,
    end_line: Option<usize>,
}

fn first() -> usize {
    1
}

const LINE_NOTE: &str = "[remainder of line omitted]\n";

fn read_files(ws: &Workspace, args: ReadFiles, limit: usize) -> Result<Value> {
    if !(1..=10).contains(&args.files.len()) {
        return Err(InvalidArguments);
    }
    let ranges = args
        .files
        .into_iter()
        .map(|value| {
            let range: Range = parse(value)?;
            let end = range.end_line.unwrap_or(1_000_000_000);
            if range.path.is_empty()
                || range.start_line == 0
                || end < range.start_line
                || end > 1_000_000_000
            {
                return Err(InvalidArguments);
            }
            Ok(range)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut files = vec![];
    let mut text = String::new();
    let mut truncated = false;
    for range in ranges {
        let local = relative(&range.path);
        let path = local.as_deref().unwrap_or("[invalid path]");
        let start = range.start_line;
        if truncated {
            files.push(json!({"path":path,"skipped":true,"truncated":true}));
            continue;
        }
        // Reserve a note even if an earlier file consumed nearly the whole response.
        let remaining = limit.saturating_sub(text.len() + NOTICE.len() + LINE_NOTE.len());
        let result = ws
            .target(&range.path, false)
            .and_then(|target| read_capped(&target, EDIT_LIMIT))
            .and_then(|bytes| {
                if binary(&bytes) {
                    Err(BinaryFile)
                } else {
                    Ok(bytes)
                }
            });
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(error) => {
                let code = error.details().0;
                let header = format!("== {path}: error: {code} ==\n");
                if header.len() <= remaining {
                    text.push_str(&header);
                } else {
                    truncated = true;
                }
                files.push(json!({"path":path,"error":code}));
                continue;
            }
        };
        let hash = hash(&bytes);
        let header = |end| format!("== {path} lines {start}-{end} hash {hash} ==\n");
        let mut next = start;
        let mut body = String::new();
        let mut content = String::new();
        let mut line_truncated = false;
        let count = range.end_line.unwrap_or(usize::MAX) - (start - 1);
        for raw in bytes
            .split_inclusive(|&b| b == b'\n')
            .skip(start - 1)
            .take(count)
        {
            // Never decode more than a response's worth of a single long line.
            let raw = String::from_utf8_lossy(&raw[..raw.len().min(limit)]);
            let line = raw.trim_end_matches('\n');
            let prefix = format!("{next:4}\t");
            let used = header(next).len() + body.len() + prefix.len() + 1;
            if used + line.len() > remaining {
                truncated = true;
                if next == start {
                    // Continuations have line granularity. Even a header that
                    // cannot fit must not send the caller back to this line.
                    if used <= remaining {
                        let end = line.floor_char_boundary(remaining - used);
                        body.push_str(&prefix);
                        body.push_str(&line[..end]);
                        body.push('\n');
                        content.push_str(&line[..end]);
                    }
                    line_truncated = true;
                    next += 1;
                }
                break;
            }
            body.push_str(&prefix);
            body.push_str(line);
            body.push('\n');
            content.push_str(&raw);
            next += 1;
        }
        let end = next - 1;
        if header(end).len() + body.len() <= remaining {
            text.push_str(&header(end));
            text.push_str(&body);
        } else {
            truncated = true;
        }
        let mut item = json!({"path":path,"hash":hash,"start_line":start,"end_line":end,"content":content,"truncated":truncated});
        if truncated && next > start {
            item["next_line"] = json!(next);
        }
        if line_truncated {
            text.push_str(LINE_NOTE);
            item["line_truncated"] = json!(true);
        }
        files.push(item);
    }
    if truncated {
        text.push_str(NOTICE);
    }
    Ok(success(text, json!({"files":files,"truncated":truncated})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteFile {
    path: String,
    content: String,
    mode: String,
}

fn write_file(ws: &Workspace, args: WriteFile, limit: usize) -> Result<Value> {
    let mode = args.mode.as_str();
    if !matches!(mode, "create" | "overwrite" | "append") {
        return Err(InvalidArguments);
    }
    let path = relative(&args.path)?;
    let target = ws.target(&path, true)?;
    let bytes = args.content.as_bytes();
    let hash = match mode {
        "overwrite" => {
            target.replace(bytes, target.mode()?.unwrap_or(0o644), || Ok(()))?;
            hash(bytes)
        }
        "append" => {
            let mut file = target.open(libc::O_RDWR | libc::O_CREAT | libc::O_APPEND)?;
            file.write_all(bytes)?;
            use std::io::Seek;
            file.flush()?;
            let expected_len = file.metadata()?.len();
            file.rewind()?;
            let digest = hash_exact(&file, expected_len)?;
            if file.metadata()?.len() != expected_len {
                return Err(Conflict);
            }
            digest
        }
        _ => {
            target
                .open(libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?
                .write_all(bytes)?;
            hash(bytes)
        }
    };
    let mut text = format!("{mode}: {} bytes written, hash {hash}\n{path}", bytes.len());
    truncate_text(&mut text, limit);
    Ok(success(
        text,
        json!({"path":path,"mode":mode,"bytes_written":bytes.len(),"hash":hash}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditFile {
    path: String,
    edits: Vec<Edit>,
    expected_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old_text: String,
    new_text: String,
}

const EDIT_LIMIT: usize = 32 * 1024 * 1024;

fn verify_original(target: &Target, original: &[u8]) -> Result<()> {
    match read_capped(target, EDIT_LIMIT) {
        Ok(bytes) if bytes == original => Ok(()),
        _ => Err(Conflict),
    }
}

#[test]
fn concurrent_change_prevents_rename_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "before").unwrap();
    let target = ws.target("file", true).unwrap();
    let result = target.replace(b"new", 0o644, || {
        std::fs::write(&file, "concurrent").unwrap();
        verify_original(&target, b"before")
    });
    assert_eq!(result, Err(Conflict));
    assert_eq!(std::fs::read(&file).unwrap(), b"concurrent");
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
}

fn edit_file(ws: &Workspace, args: EditFile, limit: usize) -> Result<Value> {
    if !(1..=50).contains(&args.edits.len()) || args.edits.iter().any(|e| e.old_text.is_empty()) {
        return Err(InvalidArguments);
    }
    let path = relative(&args.path)?;
    let target = ws.target(&path, true)?;
    let mode = target.mode()?.ok_or(NotFound)?;
    let bytes = read_capped(&target, EDIT_LIMIT)?;
    let previous_hash = hash(&bytes);
    if args.expected_hash.is_some_and(|h| h != previous_hash) {
        return Err(Conflict);
    }
    if binary(&bytes) {
        return Err(BinaryFile);
    }
    let original = std::str::from_utf8(&bytes).map_err(|_| BinaryFile)?;
    let mut replacements = vec![];
    for edit in args.edits {
        let start = original.find(&edit.old_text).ok_or(NoMatch)?;
        // Advance one scalar, not one match, so "aa" in "aaa" is ambiguous.
        if original[original.ceil_char_boundary(start + 1)..].contains(&edit.old_text) {
            return Err(AmbiguousMatch);
        }
        replacements.push((start, start + edit.old_text.len(), edit.new_text));
    }
    replacements.sort_unstable_by_key(|r| r.0);
    let mut updated = String::new();
    let mut cursor = 0;
    let mut spans = vec![];
    for (start, end, new) in replacements {
        if start < cursor {
            return Err(Overlap);
        }
        updated.push_str(&original[cursor..start]);
        let new_start = updated.len();
        updated.push_str(&new);
        spans.push((start..end, new_start..updated.len()));
        cursor = end;
    }
    updated.push_str(&original[cursor..]);
    if updated.len() > EDIT_LIMIT {
        return Err(TooLarge);
    }
    let hash = hash(updated.as_bytes());
    let mut out = DiffBuffer {
        text: String::new(),
        limit,
    };
    let diff_truncated = writeln!(out, "hash {hash}\n--- a/{path}\n+++ b/{path}")
        .and_then(|()| diff(&mut out, original, &updated, &spans))
        .is_err();
    target.replace(updated.as_bytes(), mode, || {
        verify_original(&target, &bytes)
    })?;
    Ok(success(
        out.text,
        json!({"path":path,"hash":hash,"previous_hash":previous_hash,"changes":spans.len(),"diff_truncated":diff_truncated}),
    ))
}

struct DiffBuffer {
    text: String,
    limit: usize,
}

impl fmt::Write for DiffBuffer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() <= self.limit - self.text.len() {
            self.text.push_str(s);
            return Ok(());
        }
        const SUFFIX: &str = "\n[truncated: remaining diff omitted]";
        let end = self.limit.saturating_sub(SUFFIX.len());
        if self.text.len() > end {
            self.text.truncate(self.text.floor_char_boundary(end));
        } else {
            self.text
                .push_str(&s[..s.floor_char_boundary(end - self.text.len())]);
        }
        self.text.push_str(SUFFIX);
        Err(fmt::Error)
    }
}

// Expand each pair of byte spans to complete lines. Unchanged bytes between
// those spans are identical on both sides, including their newline boundaries.
type Span = std::ops::Range<usize>;
fn diff(out: &mut DiffBuffer, old: &str, new: &str, spans: &[(Span, Span)]) -> fmt::Result {
    fn start(s: &str, pos: usize) -> usize {
        s[..pos].rfind('\n').map_or(0, |i| i + 1)
    }
    fn end(s: &str, pos: usize) -> usize {
        s[pos..].find('\n').map_or(s.len(), |i| pos + i + 1)
    }
    fn lines(s: &str) -> usize {
        s.split_inclusive('\n').count()
    }
    fn emit(out: &mut DiffBuffer, prefix: char, part: &str) -> fmt::Result {
        for line in part.split_inclusive('\n') {
            out.write_char(prefix)?;
            out.write_str(line)?;
            if !line.ends_with('\n') {
                out.write_str("\n\\ No newline at end of file\n")?;
            }
        }
        Ok(())
    }
    let mut blocks: Vec<(Span, Span)> = vec![];
    for (a, b) in spans {
        let complete = start(old, a.end) == a.end && start(new, b.end) == b.end;
        let expand =
            |s: &str, r: &Span| start(s, r.start)..if complete { r.end } else { end(s, r.end) };
        let left = expand(old, a);
        let right = expand(new, b);
        if let Some((prev, next)) = blocks.last_mut()
            && left.start <= prev.end
        {
            prev.end = prev.end.max(left.end);
            next.end = next.end.max(right.end);
        } else {
            blocks.push((left, right));
        }
    }
    let mut i = 0;
    let (mut old_pos, mut new_pos, mut old_lines, mut new_lines) = (0, 0, 0, 0);
    while i < blocks.len() {
        let (first, second) = &blocks[i];
        let mut j = i;
        while j + 1 < blocks.len() && lines(&old[blocks[j].0.end..blocks[j + 1].0.start]) <= 6 {
            j += 1;
        }
        let (last, other) = &blocks[j];
        let mut lo = first.start;
        let mut hi = last.end;
        for _ in 0..3 {
            lo = start(old, lo.saturating_sub(1));
            hi = end(old, hi);
        }
        let new_lo = second.start - (first.start - lo);
        let new_hi = other.end + (hi - last.end);
        old_lines += lines(&old[old_pos..lo]);
        new_lines += lines(&new[new_pos..new_lo]);
        let n = lines(&old[lo..hi]);
        let m = lines(&new[new_lo..new_hi]);
        writeln!(
            out,
            "@@ -{},{n} +{},{m} @@",
            old_lines + usize::from(n > 0),
            new_lines + usize::from(m > 0)
        )?;
        let mut pos = lo;
        for (a, b) in &blocks[i..=j] {
            emit(out, ' ', &old[pos..a.start])?;
            emit(out, '-', &old[a.clone()])?;
            emit(out, '+', &new[b.clone()])?;
            pos = a.end;
        }
        emit(out, ' ', &old[pos..hi])?;
        old_lines += n;
        new_lines += m;
        old_pos = hi;
        new_pos = new_hi;
        i = j + 1;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    #[serde(default = "root")]
    path: String,
}

const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/opt/homebrew/bin:/opt/cargo/bin";

fn probe_command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env(
            "PATH",
            if program == "git" {
                "/usr/bin:/bin"
            } else {
                SYSTEM_PATH
            },
        )
        .env("HOME", "/tmp")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ASKPASS", "/bin/false")
        .env("GIT_SSH_COMMAND", "false")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn probe(command: &mut Command, seconds: u64) -> Option<String> {
    timeout(Duration::from_secs(seconds), async {
        let mut child = command.spawn().ok()?;
        let mut output = vec![];
        child
            .stdout
            .take()?
            .take(1024 * 1024)
            .read_to_end(&mut output)
            .await
            .ok()?;
        if !child.wait().await.ok()?.success() {
            return None;
        }
        String::from_utf8(output).ok()
    })
    .await
    .ok()?
}

// Git has no switch to skip just the repository config. A separate gitdir
// prevents config reloads (including arbitrary filter.<name>.clean commands)
// between validation and status. Only copy the metadata needed for HEAD and
// the index, never config, hooks, or a gitdir/commondir pointer.
fn snapshot_gitdir(dir: &File) -> Result<tempfile::TempDir> {
    let git = git_directory(dir)?;
    let private = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    if !private.path().is_absolute() {
        return Err(OutsideWorkspace);
    }
    fs::create_dir(private.path().join("refs"))?;
    let mut head = String::new();
    git_file(&git, "HEAD")?
        .take(4097)
        .read_to_string(&mut head)?;
    if head.len() > 4096 {
        return Err(TooLarge);
    }
    fs::write(private.path().join("HEAD"), &head)?;
    let copy_optional = |name: &str, max: u64| -> Result<()> {
        let src = match git_file(&git, name) {
            Err(NotFound) => return Ok(()),
            file => file?,
        };
        let dest = private.path().join(name);
        fs::create_dir_all(dest.parent().ok_or(OutsideWorkspace)?)?;
        if io::copy(&mut src.take(max + 1), &mut File::create_new(dest)?)? > max {
            return Err(TooLarge);
        }
        Ok(())
    };
    if let Some(branch) = head.trim().strip_prefix("ref: ") {
        if !branch.starts_with("refs/heads/") || relative(branch)? != branch {
            return Err(NotRegularFile);
        }
        copy_optional(branch, 4096)?;
    }
    copy_optional("packed-refs", 2 * 1024 * 1024)?;
    copy_optional("info/exclude", 1024 * 1024)?;
    copy_optional("index", EDIT_LIMIT as u64)?;
    Ok(private)
}

async fn git_status(dir: File, git: tempfile::TempDir) -> Option<String> {
    let mut command = probe_command("git");
    command
        .env("GIT_DIR", git.path())
        .env("GIT_WORK_TREE", ".")
        .env("GIT_OBJECT_DIRECTORY", ".git/objects")
        .args(["--no-optional-locks"]);
    for setting in [
        "core.fsmonitor=false",
        "core.hooksPath=/dev/null",
        "core.pager=cat",
        "core.editor=false",
        "core.sshCommand=false",
        "diff.external=false",
        "core.attributesFile=/dev/null",
        "protocol.file.allow=never",
        "diff.ignoreSubmodules=all",
    ] {
        command.args(["-c", setting]);
    }
    command.args(["status", "--porcelain=v1", "-b", "--ignore-submodules=all"]);
    // SAFETY: the closure owns the directory through spawn. Only fchdir
    // and errno access run between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::fchdir(dir.as_raw_fd()) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    probe(&mut command, 5).await
}

async fn collect_versions(
    mut probes: tokio::task::JoinSet<Option<(&'static str, String)>>,
) -> std::collections::BTreeMap<&'static str, String> {
    let mut versions = std::collections::BTreeMap::new();
    while let Some(joined) = probes.join_next().await {
        match joined {
            Ok(Some((name, version))) => {
                versions.insert(name, version);
            }
            Ok(None) => (),
            Err(_) => tracing::warn!("workspace version probe failed"),
        }
    }
    versions
}

async fn snapshot(state: Arc<WorkerState>, args: Value, limit: usize) -> Result<Value> {
    let args: Snapshot = parse(args)?;
    let path = relative(&args.path)?;
    let guard = state.writes.clone().lock_owned().await;
    let (dir, entries, clipped, git) = blocking(state.file_slots.clone(), move || {
        let ws = state.workspace.as_ref().ok_or(NotFound)?;
        let dir = ws.snapshot_dir(&path)?;
        let (entries, clipped) = Workspace::entries(&dir, &path)?;
        let git = snapshot_gitdir(&dir).ok();
        Ok((dir, entries, clipped, git))
    })
    .await?;
    let mut probes = tokio::task::JoinSet::new();
    for tool in [
        "bash", "git", "rg", "fd", "python3", "uv", "rustc", "cargo", "clang",
    ] {
        probes.spawn(async move {
            let version = probe(probe_command(tool).current_dir("/").arg("--version"), 2).await?;
            Some((tool, version.lines().next()?.to_owned()))
        });
    }
    let status = match git {
        Some(git) => git_status(dir, git).await,
        None => None,
    };
    drop(guard);
    let versions = collect_versions(probes).await;
    let mut structure = vec![];
    let mut key_files = vec![];
    let mut git = vec![];
    let mut tools = std::collections::BTreeMap::new();
    let mut text = String::new();
    let mut truncated = clipped || entries.len() > 100;
    let mut push = |line: &str| {
        if text.len() + line.len() + 1 + NOTICE.len() > limit {
            truncated = true;
            return false;
        }
        text.push_str(line);
        text.push('\n');
        true
    };
    push("structure:");
    for entry in entries.iter().take(100) {
        if !push(&entry.path) {
            break;
        }
        structure.push(&entry.path);
    }
    push("key files:");
    for entry in &entries {
        let name = entry.path.rsplit('/').next().unwrap_or_default();
        if !entry.directory
            && (name.starts_with("README")
                || matches!(
                    name,
                    "Cargo.toml"
                        | "package.json"
                        | "pyproject.toml"
                        | "go.mod"
                        | "Makefile"
                        | "Dockerfile"
                        | "AGENTS.md"
                ))
        {
            if !push(&format!("{} ({} bytes)", entry.path, entry.size)) {
                break;
            }
            key_files.push(json!({"path":entry.path,"size":entry.size}));
        }
    }
    if let Some(status) = &status {
        push("git:");
        for line in status.lines().take(50) {
            if !push(line) {
                break;
            }
            git.push(line);
        }
    } else {
        push("git: unavailable");
    }
    push("versions:");
    for (name, version) in versions {
        if push(&format!("{name}: {version}")) {
            tools.insert(name, version);
        }
    }
    truncated |= status.as_ref().is_some_and(|s| s.lines().nth(50).is_some());
    if truncated {
        text.push_str(NOTICE);
    }
    let mut structured =
        json!({"structure":structure,"key_files":key_files,"versions":tools,"truncated":truncated});
    if status.is_some() {
        structured["git"] = json!(git);
    }
    Ok(success(text, structured))
}

#[test]
fn scan_budget_counts_skips_and_nonmatches() {
    let dir = tempfile::tempdir().unwrap();
    let ws = Workspace::new(dir.path()).unwrap();
    for (name, content) in [("a", "\0"), ("b", "miss"), ("c", "hit")] {
        fs::write(dir.path().join(name), content).unwrap();
    }
    let args = parse(json!({"query":"hit"})).unwrap();
    let result = search_bounded(&ws, args, 1024, 2).unwrap();
    let data = &result["structured"];
    assert_eq!(data["files_scanned"], 1);
    assert_eq!(data["files_skipped"], 1);
    assert_eq!(data["matches"], json!([]));
    assert_eq!(data["truncated"], true);
}

#[tokio::test]
async fn cancelled_request_keeps_its_slot_until_blocking_work_finishes() {
    let slots = Arc::new(Semaphore::new(1));
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let task = tokio::spawn(blocking(slots.clone(), move || {
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(5))
            .map_err(|_| Internal)
    }));
    ready.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(slots.available_permits(), 0);
    release.send(()).unwrap();
    timeout(Duration::from_secs(2), blocking(slots, || Ok(())))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn git_status_uses_original_directory_after_replacement() {
    if probe(probe_command("git").current_dir("/").arg("--version"), 2)
        .await
        .is_none()
    {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(repo.join(".git/objects")).unwrap();
    fs::create_dir_all(repo.join(".git/refs/heads")).unwrap();
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/fixture\n").unwrap();
    fs::write(repo.join("original"), "").unwrap();
    let ws = Workspace::new(root.path()).unwrap();
    let dir = ws.snapshot_dir("repo").unwrap();
    let git = snapshot_gitdir(&dir).unwrap();
    // A config reload would now fail. A path-based chdir would see the decoy.
    fs::write(repo.join(".git/config"), "[invalid").unwrap();
    fs::rename(&repo, root.path().join("moved")).unwrap();
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("decoy"), "").unwrap();
    let status = git_status(dir, git).await.unwrap();
    assert!(
        status.contains("fixture") && status.contains("?? original"),
        "{status}"
    );
    assert!(!status.contains("decoy"));
}

#[tokio::test]
async fn probe_panic_preserves_remaining_versions() {
    let mut probes = tokio::task::JoinSet::new();
    let failed = probes.spawn(async { panic!("probe failed") });
    while !failed.is_finished() {
        tokio::task::yield_now().await;
    }
    probes.spawn(async { Some(("git", "one".into())) });
    probes.spawn(async { Some(("cargo", "two".into())) });
    let versions = collect_versions(probes).await;
    assert_eq!(versions["git"], "one");
    assert_eq!(versions["cargo"], "two");
}
