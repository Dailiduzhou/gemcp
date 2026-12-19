use super::{
    WorkerState,
    workspace::{Target, Workspace, excluded, relative},
};
use crate::protocol::truncate_text;
use globset::Glob;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Error {
    InvalidArguments,
    OutsideWorkspace,
    NotFound,
    IsDirectory,
    NotRegularFile,
    BinaryFile,
    AlreadyExists,
    NoMatch,
    AmbiguousMatch,
    Overlap,
    InvalidRegex,
    TooLarge,
    Conflict,
    Internal,
}
use Error::*;
pub(super) type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn details(self) -> (&'static str, &'static str) {
        match self {
            InvalidArguments => ("invalid_arguments", "invalid tool arguments"),
            OutsideWorkspace => ("outside_workspace", "path is outside the workspace"),
            NotFound => ("not_found", "file or directory not found"),
            IsDirectory => ("is_directory", "path is a directory"),
            NotRegularFile => ("not_regular_file", "unsupported file type or link"),
            BinaryFile => ("binary_file", "file is not text"),
            AlreadyExists => ("already_exists", "file already exists"),
            NoMatch => ("no_match", "original text not found"),
            AmbiguousMatch => ("ambiguous_match", "original text occurs more than once"),
            Overlap => ("overlap", "edits overlap"),
            InvalidRegex => ("invalid_regex", "invalid or oversized regular expression"),
            TooLarge => ("too_large", "input exceeds size limit"),
            Conflict => ("conflict", "file changed since it was read"),
            Internal => ("internal", "workspace operation failed"),
        }
    }

    fn response(self) -> Value {
        let (code, message) = self.details();
        json!({"ok":false,"error":{"code":code,"message":message}})
    }
}

fn success(text: String, structured: Value) -> Value {
    json!({"ok":true,"text":text,"structured":structured})
}

fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T> {
    // Optional fields cannot be null. Also reject positional arrays, which
    // serde can otherwise deserialize as structs (e.g. an edit pair).
    if args.as_object().is_none_or(|o| {
        o.values().any(|v| {
            v.is_null()
                || v.as_array()
                    .is_some_and(|items| items.iter().any(|item| !item.is_object()))
        })
    }) {
        return Err(InvalidArguments);
    }
    serde_json::from_value(args).map_err(|_| InvalidArguments)
}

pub(super) async fn execute(state: Arc<WorkerState>, op: String, mut args: Value) -> Value {
    let limit = args
        .as_object_mut()
        .and_then(|a| a.remove("max_output_bytes"))
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1024, 1048576) as usize)
        .unwrap_or(state.max_output_bytes);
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
    tokio::task::spawn_blocking(move || {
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
    .unwrap_or(Err(Internal))
    .unwrap_or_else(Error::response)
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

fn list(ws: &Workspace, args: List, budget: usize) -> Result<Value> {
    let limit = args.limit.unwrap_or(200);
    if !(1..=1000).contains(&limit) {
        return Err(InvalidArguments);
    }
    let glob = args
        .glob
        .map(|s| Glob::new(&s).map(|g| g.compile_matcher()))
        .transpose()
        .map_err(|_| InvalidArguments)?;
    let path = relative(&args.path)?;
    if !ws.traversal(&path)? {
        return Err(InvalidArguments);
    }
    let mut text = String::new();
    let mut entries = vec![];
    let mut truncated = false;
    ws.walk(&path, |name| {
        if glob.as_ref().is_some_and(|g| !g.is_match(name)) {
            return true;
        }
        if entries.len() == limit || text.len() + name.len() + 1 + NOTICE.len() > budget {
            truncated = true;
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
    let mut data = Vec::new();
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
    let mut truncated = false;
    let mut scan = |name: &str| {
        const MAX: usize = 2 * 1024 * 1024;
        let data = match ws.target(name, false).and_then(|t| read_capped(&t, MAX)) {
            Ok(data) if !binary(&data) => data,
            Err(TooLarge) => {
                files_skipped += 1;
                oversized += 1;
                return true;
            }
            _ => {
                files_skipped += 1;
                return true;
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
                    truncated = true;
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
                            truncated = true;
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
                    truncated = true;
                    return false;
                }
            }
        }
        true
    };
    if directory {
        ws.walk(&path, &mut scan)?;
    } else if path
        .rsplit_once('/')
        .is_some_and(|(p, _)| p.split('/').any(excluded))
    {
        files_skipped += 1;
    } else {
        scan(&path);
    }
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

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut digest = String::from("sha256:");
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

// Hash the whole file, keeping only the requested prefix in memory.
fn read_range(
    mut file: File,
    start: usize,
    end: usize,
    limit: usize,
) -> Result<(String, String, bool)> {
    let mut sha = Sha256::new();
    let mut buffer = [0; 65536];
    let mut sample = Vec::new();
    let mut data = Vec::new();
    let mut more = false;
    let mut line = 1;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        let chunk = &buffer[..n];
        sha.update(chunk);
        if sample.len() < SAMPLE + 3 {
            sample.extend_from_slice(&chunk[..n.min(SAMPLE + 3 - sample.len())]);
            if sample.len() == SAMPLE + 3 && binary(&sample) {
                return Err(BinaryFile);
            }
        }
        if more || line > end {
            continue;
        }
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            if line > end {
                break;
            }
            if line >= start {
                let take = part.len().min(limit - data.len());
                data.extend_from_slice(&part[..take]);
                if take < part.len() {
                    more = true;
                    break;
                }
            }
            if part.ends_with(b"\n") {
                line += 1;
            }
        }
    }
    if binary(&sample) {
        return Err(BinaryFile);
    }
    Ok((
        hex_digest(&sha.finalize()),
        String::from_utf8_lossy(&data).into_owned(),
        more,
    ))
}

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
        let remaining = limit - text.len() - NOTICE.len();
        let result = ws
            .target(&range.path, false)
            .and_then(|target| target.open(libc::O_RDONLY))
            .and_then(|file| read_range(file, start, range.end_line.unwrap_or(usize::MAX), limit));
        let (hash, data, more) = match result {
            Ok(value) => value,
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
        let header = |end| format!("== {path} lines {start}-{end} hash {hash} ==\n");
        let mut next = start;
        let mut body = String::new();
        let mut content = String::new();
        let mut line_truncated = false;
        for raw in data.split_inclusive('\n') {
            let line = raw.trim_end_matches('\n');
            let prefix = format!("{next:4}\t");
            let used = header(next).len() + body.len() + prefix.len() + 1;
            if used + line.len() > remaining {
                truncated = true;
                if next == start && used < remaining && used + line.len() + NOTICE.len() > limit {
                    let end = line.floor_char_boundary(remaining - used);
                    body.push_str(&prefix);
                    body.push_str(&line[..end]);
                    body.push('\n');
                    content.push_str(&line[..end]);
                    line_truncated = true;
                    next += 1;
                }
                break;
            }
            body.push_str(&prefix);
            body.push_str(line);
            body.push('\n');
            content.push_str(raw);
            next += 1;
        }
        truncated |= more;
        let end = next - 1;
        if header(end).len() + body.len() <= remaining {
            text.push_str(&header(end));
            text.push_str(&body);
        } else {
            truncated = true;
        }
        let mut item = json!({"path":path,"hash":hash,"start_line":start,"end_line":end,"content":content,"truncated":truncated});
        if truncated {
            item["next_line"] = json!(next);
        }
        if line_truncated {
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
            file.rewind()?;
            let mut sha = Sha256::new();
            let mut buf = [0; 65536];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                sha.update(&buf[..n]);
            }
            hex_digest(&sha.finalize())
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
    let hash = hash(updated.as_bytes());
    let mut text = format!("hash {hash}\n--- a/{path}\n+++ b/{path}\n");
    diff(&mut text, original, &updated, &spans, limit);
    let diff_truncated = truncate_text(&mut text, limit);
    target.replace(updated.as_bytes(), mode, || {
        verify_original(&target, &bytes)
    })?;
    Ok(success(
        text,
        json!({"path":path,"hash":hash,"previous_hash":previous_hash,"changes":spans.len(),"diff_truncated":diff_truncated}),
    ))
}

// Expand each pair of byte spans to complete lines. Unchanged bytes between
// those spans are identical on both sides, including their newline boundaries.
type Span = std::ops::Range<usize>;
fn diff(out: &mut String, old: &str, new: &str, spans: &[(Span, Span)], limit: usize) {
    fn start(s: &str, pos: usize) -> usize {
        s[..pos].rfind('\n').map_or(0, |i| i + 1)
    }
    fn end(s: &str, pos: usize) -> usize {
        s[pos..].find('\n').map_or(s.len(), |i| pos + i + 1)
    }
    fn lines(s: &str) -> usize {
        s.split_inclusive('\n').count()
    }
    fn emit(out: &mut String, prefix: char, part: &str) {
        for line in part.split_inclusive('\n') {
            out.push(prefix);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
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
    while i < blocks.len() && out.len() <= limit {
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
        out.push_str(&format!(
            "@@ -{},{n} +{},{m} @@\n",
            old_lines + usize::from(n > 0),
            new_lines + usize::from(m > 0)
        ));
        let mut pos = lo;
        for (a, b) in &blocks[i..=j] {
            emit(out, ' ', &old[pos..a.start]);
            emit(out, '-', &old[a.clone()]);
            emit(out, '+', &new[b.clone()]);
            pos = a.end;
        }
        emit(out, ' ', &old[pos..hi]);
        old_lines += n;
        new_lines += m;
        old_pos = hi;
        new_pos = new_hi;
        i = j + 1;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    #[serde(default = "root")]
    path: String,
}

const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/opt/homebrew/bin:/opt/cargo/bin";

async fn probe(program: &str, args: &[&str], cwd: &Path, seconds: u64) -> Option<String> {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("HOME", "/tmp")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if program == "git" && args.first() == Some(&"-C") {
        command
            .env("GIT_DIR", cwd.join(".git"))
            .env("GIT_WORK_TREE", cwd);
    }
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

async fn git_status(dir: &Path) -> Option<String> {
    // Never let Git discover a parent repository, follow a gitdir pointer,
    // or load external filters from local configuration.
    let git = dir.join(".git");
    if !git.symlink_metadata().ok()?.is_dir()
        || git.join("commondir").symlink_metadata().is_ok()
        || [
            "config",
            "HEAD",
            "index",
            "objects",
            "refs",
            "config.worktree",
        ]
        .iter()
        .any(|name| {
            git.join(name)
                .symlink_metadata()
                .is_ok_and(|m| !m.is_file() && !m.is_dir())
        })
    {
        return None;
    }
    let root = dir.to_str()?;
    let keys = probe(
        "git",
        &[
            "-C",
            root,
            "config",
            "--local",
            "--no-includes",
            "--name-only",
            "--list",
        ],
        dir,
        2,
    )
    .await?;
    if keys.lines().any(|key| {
        let key = key.to_ascii_lowercase();
        key.starts_with("filter.")
            || key.starts_with("include")
            || key == "core.worktree"
            || key == "extensions.worktreeconfig"
    }) {
        return None;
    }
    probe(
        "git",
        &[
            "-C",
            root,
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "diff.ignoreSubmodules=all",
            "status",
            "--porcelain=v1",
            "-b",
            "--ignore-submodules=all",
        ],
        dir,
        5,
    )
    .await
}

async fn snapshot(state: Arc<WorkerState>, args: Value, limit: usize) -> Result<Value> {
    let args: Snapshot = parse(args)?;
    let path = relative(&args.path)?;
    let writes = state.writes.clone();
    let (dir, entries) = tokio::task::spawn_blocking(move || {
        let ws = state.workspace.as_ref().ok_or(NotFound)?;
        if !ws.traversal(&path)? || path.split('/').any(excluded) {
            return Err(InvalidArguments);
        }
        Ok((ws.root.join(&path), ws.entries(&path)?))
    })
    .await
    .map_err(|_| Internal)??;
    let mut probes = tokio::task::JoinSet::new();
    for tool in [
        "bash", "git", "rg", "fd", "python3", "uv", "rustc", "cargo", "clang",
    ] {
        probes.spawn(async move {
            let version = probe(tool, &["--version"], Path::new("/"), 2).await?;
            Some((tool, version.lines().next()?.to_owned()))
        });
    }
    let status = {
        // Keep file-tool writes from changing Git configuration between
        // the safety checks and the status invocation.
        let _guard = writes.lock().await;
        git_status(&dir).await
    };
    let mut versions = std::collections::BTreeMap::new();
    while let Some(Ok(result)) = probes.join_next().await {
        if let Some((name, version)) = result {
            versions.insert(name, version);
        }
    }
    let mut structure = vec![];
    let mut key_files = vec![];
    let mut git = vec![];
    let mut tools = std::collections::BTreeMap::new();
    let mut text = String::new();
    let mut truncated = entries.len() > 100;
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
