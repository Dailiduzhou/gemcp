use super::{
    WorkerState,
    tool::{Error::*, Result, output_budget, parse, success},
};
use crate::config::valid_hostname;
use encoding_rs::{Encoding, UTF_8};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet, net::IpAddr, os::unix::process::ExitStatusExt, path::Path,
    process::Stdio, time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    net::lookup_host,
    process::Command,
    time::{Instant, timeout_at},
};
use url::{Host, Url};

#[cfg(test)]
mod tests;

const MAX_REDIRECTS: usize = 5;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: u64 = 128 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    url: String,
}

pub(super) async fn execute(state: &WorkerState, mut args: Value) -> Result<Value> {
    let limit = output_budget(&mut args, state.max_output_bytes)?;
    let args: Args = parse(args)?;
    if args.url.is_empty() {
        return Err(InvalidArguments);
    }
    let resolve = |host: String, port| async move {
        #[cfg(test)]
        if let Some((_, ip)) = &state.web_fixture {
            return Ok(vec![*ip]);
        }
        let addresses = lookup_host((host, port)).await.map_err(|_| FetchFailed)?;
        Ok(addresses.map(|a| a.ip()).collect())
    };
    let program = Path::new("curl");
    #[cfg(test)]
    let program = state
        .web_fixture
        .as_ref()
        .map_or(program, |(path, _)| path.as_path());
    fetch(&args.url, limit, resolve, |url, ip, deadline| async move {
        fetch_once(program, &url, ip, deadline).await
    })
    .await
}

fn validate_url(mut url: Url) -> Result<Url> {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.port_or_known_default(), Some(80 | 443))
    {
        return Err(InvalidUrl);
    }
    if let Host::Domain(name) = url.host().ok_or(InvalidUrl)? {
        // Disallow curl --resolve metacharacters and normalize the root dot
        // so the URL and curl DNS cache key have exactly the same host.
        let host = name.strip_suffix('.').unwrap_or(name);
        if !valid_hostname(host) {
            return Err(InvalidUrl);
        }
        if host != name {
            let host = host.to_owned();
            url.set_host(Some(&host)).map_err(|_| InvalidUrl)?;
        }
    }
    url.set_fragment(None);
    Ok(url)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_documentation()
                || a == 0
                || a >= 224
                || matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                ))
        }
        IpAddr::V6(v6) => {
            // Inside 2000::/3 exclude all of 2001::/23, both documentation
            // prefixes and 6to4, even where special-purpose exceptions exist.
            let [a, b, ..] = v6.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

async fn fetch<D, R>(
    original: &str,
    limit: usize,
    mut resolve: impl FnMut(String, u16) -> D,
    mut request: impl FnMut(Url, IpAddr, Instant) -> R,
) -> Result<Value>
where
    D: Future<Output = Result<Vec<IpAddr>>>,
    R: Future<Output = Result<Response>>,
{
    let deadline = Instant::now() + FETCH_TIMEOUT;
    let mut url = validate_url(Url::parse(original).map_err(|_| InvalidUrl)?)?;
    let mut visited = HashSet::new();
    for redirects in 0..=MAX_REDIRECTS {
        if !visited.insert(url.clone()) {
            return Err(FetchFailed);
        }
        let addresses = match url.host().ok_or(InvalidUrl)? {
            Host::Ipv4(v4) => vec![IpAddr::V4(v4)],
            Host::Ipv6(v6) => vec![IpAddr::V6(v6)],
            Host::Domain(host) => {
                let port = url.port_or_known_default().ok_or(InvalidUrl)?;
                timeout_at(deadline, resolve(host.to_owned(), port))
                    .await
                    .map_err(|_| Timeout)??
            }
        };
        if addresses.iter().any(|&ip| !is_public_ip(ip)) {
            return Err(BlockedTarget);
        }
        let ip = addresses
            .iter()
            .copied()
            .find(IpAddr::is_ipv4)
            .or_else(|| addresses.first().copied())
            .ok_or(FetchFailed)?;
        let response = request(url.clone(), ip, deadline).await?;
        match response.status {
            200..=299 => return render(original, &url, redirects, response, limit),
            status if is_redirect(status) => {
                let location = response
                    .location
                    .filter(|s| !s.is_empty())
                    .ok_or(FetchFailed)?;
                let next = url.join(&location).map_err(|_| FetchFailed)?;
                url = validate_url(next).map_err(|_| FetchFailed)?;
            }
            _ => return Err(HttpStatus),
        }
    }
    Err(FetchFailed)
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

#[derive(Debug, Default)]
struct Response {
    status: u16,
    content_type: Option<String>,
    encoding: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
    truncated: bool,
}

async fn fetch_once(program: &Path, url: &Url, ip: IpAddr, deadline: Instant) -> Result<Response> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(Timeout)?;
    let mut command = Command::new(program);
    // --disable must be first to suppress curlrc. Globbing would allow a
    // single argument to trigger multiple transfers outside our hop loop.
    command
        .env_clear()
        .env("HOME", "/tmp")
        .env("PATH", "/usr/bin:/bin")
        .args([
            "--disable",
            "--globoff",
            "--silent",
            "--show-error",
            "--no-buffer",
            "--noproxy",
            "*",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--connect-timeout",
            "5",
        ])
        .arg("--max-time")
        .arg(format!("{:.3}", remaining.as_secs_f64().max(0.001)));
    if let Some(Host::Domain(host)) = url.host() {
        let port = url.port_or_known_default().ok_or(InvalidUrl)?;
        let addr = match ip {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        };
        command
            .arg("--resolve")
            .arg(format!("{host}:{port}:{addr}"));
    }
    let mut child = command
        .args(["-D", "-"])
        .arg("-H")
        .arg("Accept: text/html, application/xhtml+xml, text/plain;q=0.9, application/json;q=0.8, */*;q=0.1")
        .args(["-H", "Accept-Encoding: identity", "--", url.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| FetchFailed)?;

    // Keep the pipe open through wait so closing it cannot race our kill
    // and turn an intentional cutoff into a curl write error.
    let mut stdout = child.stdout.take().ok_or(FetchFailed)?;
    let transfer = async {
        let response = read_response(&mut stdout).await;
        let cutoff = response
            .as_ref()
            .is_ok_and(|r| r.truncated || is_redirect(r.status));
        if cutoff || response.is_err() {
            let _ = child.start_kill();
        }
        let exit = child.wait().await.map_err(|_| FetchFailed)?;
        // A completed curl can race start_kill(). Preserve its actual error.
        match exit.code() {
            Some(0) => response,
            Some(28) => Err(Timeout),
            None if cutoff && exit.signal() == Some(libc::SIGKILL) => response,
            _ => Err(FetchFailed),
        }
    };
    match timeout_at(deadline, transfer).await {
        Ok(result) => result,
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(Timeout)
        }
    }
}

async fn read_response(stdout: impl AsyncRead + Unpin) -> Result<Response> {
    // Limit the entire header sequence, including interim responses. Keep
    // the same buffered reader for any body bytes read with the last line.
    let mut reader = BufReader::new(stdout);
    let mut headers = (&mut reader).take(MAX_HEADER_BYTES);
    let mut raw = Vec::new();
    let mut response = loop {
        let start = raw.len();
        let n = headers
            .read_until(b'\n', &mut raw)
            .await
            .map_err(|_| FetchFailed)?;
        if n == 0 {
            return Err(FetchFailed);
        }
        if matches!(&raw[start..], b"\r\n" | b"\n") {
            let block = parse_headers(&String::from_utf8_lossy(&raw))?;
            if !(100..200).contains(&block.status) {
                break block;
            }
            raw.clear();
        }
    };
    if !is_redirect(response.status) {
        reader
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut response.body)
            .await
            .map_err(|_| FetchFailed)?;
        response.truncated = response.body.len() > MAX_BODY_BYTES;
        response.body.truncate(MAX_BODY_BYTES);
    }
    Ok(response)
}

fn parse_headers(raw: &str) -> Result<Response> {
    let mut lines = raw.lines().peekable();
    let line = lines.next().ok_or(FetchFailed)?;
    let status = line
        .strip_prefix("HTTP/")
        .and_then(|s| s.split_ascii_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or(FetchFailed)?;
    let mut response = Response {
        status,
        ..Response::default()
    };
    while let Some(line) = lines.next() {
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(':').ok_or(FetchFailed)?;
        let mut value = value.trim().to_owned();
        while let Some(extra) = lines.next_if(|s| s.starts_with([' ', '\t'])) {
            value.push(' ');
            value.push_str(extra.trim());
        }
        let field = match key.trim().to_ascii_lowercase().as_str() {
            "content-type" => &mut response.content_type,
            "content-encoding" => &mut response.encoding,
            "location" => &mut response.location,
            _ => continue,
        };
        if field.replace(value).is_some() {
            return Err(FetchFailed);
        }
    }
    Ok(response)
}

fn decode(response: &Response) -> Result<(String, String)> {
    if response
        .encoding
        .as_deref()
        .is_some_and(|e| !e.eq_ignore_ascii_case("identity"))
    {
        return Err(UnsupportedEncoding);
    }
    let mut parts = response
        .content_type
        .as_deref()
        .unwrap_or("text/plain")
        .split(';');
    // str::split yields at least one field, even for an empty header.
    let media = parts.next().unwrap().trim().to_ascii_lowercase();
    let html = matches!(media.as_str(), "text/html" | "application/xhtml+xml");
    let text = media.strip_prefix("text/").is_some_and(|subtype| {
        (1..=127).contains(&subtype.len())
            && subtype
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_~|".contains(&b))
    });
    if !(html || text || media == "application/json") {
        return Err(UnsupportedContentType);
    }
    let encoding = parts
        .find_map(|part| {
            let (key, value) = part.split_once('=')?;
            if !key.trim().eq_ignore_ascii_case("charset") {
                return None;
            }
            Encoding::for_label(value.trim().trim_matches(['"', '\'']).as_bytes())
        })
        .unwrap_or(UTF_8);
    let (decoded, _, _) = encoding.decode(&response.body);
    Ok((
        media,
        if html {
            html_to_text(&decoded)
        } else {
            decoded.into_owned()
        },
    ))
}

fn render(
    original: &str,
    url: &Url,
    redirects: usize,
    response: Response,
    limit: usize,
) -> Result<Value> {
    const NOTICE: &str = "\n[truncated]";
    let (media, body) = decode(&response)?;
    let mut source = url.to_string();
    // Keep space for all labels and the notice even with a very long URL.
    let shortened = crate::protocol::truncate_text(&mut source, limit - 256 - media.len());
    let header = |truncated| {
        format!(
            "source: {source}\ncontent-type: {media}\nredirects: {redirects}\ntruncated: {truncated}\n[untrusted web content]\n---\n"
        )
    };
    let mut text = header(false);
    let truncated = shortened || response.truncated || text.len() + body.len() > limit;
    let text_bytes = if truncated {
        text = header(true);
        let end = body.floor_char_boundary((limit - text.len() - NOTICE.len()).min(body.len()));
        text.push_str(&body[..end]);
        text.push_str(NOTICE);
        end
    } else {
        text.push_str(&body);
        body.len()
    };
    Ok(success(
        text,
        json!({
            "url":original.split('#').next(), "final_url":url.as_str(), "status":response.status,
            "content_type":media, "redirects":redirects, "truncated":truncated,
            "bytes_received":response.body.len(), "text_bytes":text_bytes
        }),
    ))
}

fn entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = if let Some(hex) = number.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                number.parse().ok()?
            };
            char::from_u32(code).filter(|&c| c != '\0')
        }
    }
}

fn append_decoded(mut input: &str, out: &mut String) {
    while let Some((before, rest)) = input.split_once('&') {
        out.push_str(before);
        // Bound lookahead even for long runs of unterminated entities.
        let end = rest.bytes().take(32).position(|b| b == b';');
        if let Some(end) = end
            && let Some(ch) = entity(&rest[..end])
        {
            out.push(ch);
            input = &rest[end + 1..];
        } else {
            out.push('&');
            input = rest;
        }
    }
    out.push_str(input);
}

fn tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (i, b) in tag.bytes().enumerate() {
        match quote {
            Some(q) if q == b => quote = None,
            None if b == b'\'' || b == b'"' => quote = Some(b),
            None if b == b'>' => return Some(i),
            _ => (),
        }
    }
    None
}

fn html_to_text(input: &str) -> String {
    // ASCII case folding preserves byte offsets into the original UTF-8.
    let lower = input.to_ascii_lowercase();
    let mut raw = String::new();
    let mut hidden = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        let rest = &lower[pos..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            let Some(end) = comment.find("-->") else {
                break;
            };
            pos += 4 + end + 3;
            continue;
        }
        let Some(tag) = rest.strip_prefix('<') else {
            let len = rest.find('<').unwrap_or(rest.len());
            if hidden.is_empty() {
                append_decoded(&input[pos..pos + len], &mut raw);
            }
            pos += len;
            continue;
        };
        if !tag.starts_with(|c: char| c.is_ascii_alphabetic() || matches!(c, '/' | '!' | '?')) {
            if hidden.is_empty() {
                raw.push('<');
            }
            pos += 1;
            continue;
        }
        let Some(end) = tag_end(tag) else { break };
        pos += end + 2;
        let tag = tag[..end].trim_end();
        let closing = tag.starts_with('/');
        // str::split also yields a first field for an empty tag.
        let name = tag
            .trim_start_matches('/')
            .split([' ', '\n', '\r', '\t', '/', '\u{c}'])
            .next()
            .unwrap();
        if closing {
            if hidden.last() == Some(&name) {
                hidden.pop();
                continue;
            }
        } else if matches!(name, "script" | "style") {
            // Raw text may contain arbitrary '<', quotes, or tag-like strings.
            let close = format!("</{name}");
            loop {
                let Some(offset) = lower[pos..].find(&close) else {
                    pos = lower.len();
                    break;
                };
                pos += offset + close.len();
                if lower[pos..]
                    .starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                {
                    pos += lower[pos..].find('>').map_or(lower.len() - pos, |i| i + 1);
                    break;
                }
            }
            continue;
        } else if matches!(name, "noscript" | "svg" | "template") {
            if !tag.ends_with('/') {
                hidden.push(name);
            }
            continue;
        }
        if !hidden.is_empty() {
            continue;
        }
        match name {
            "br" | "hr" | "p" | "div" | "li" | "ul" | "ol" | "tr" | "table" | "pre"
            | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "section" | "article"
            | "header" | "footer" | "title" | "main" | "aside" | "nav" => raw.push('\n'),
            "td" | "th" if closing => raw.push(' '),
            _ => (),
        }
    }
    let mut text = String::new();
    let mut blank = false;
    for line in raw.lines().map(str::trim) {
        if line.is_empty() {
            blank = true;
        } else {
            if !text.is_empty() {
                text.push_str(if blank { "\n\n" } else { "\n" });
            }
            text.push_str(line);
            blank = false;
        }
    }
    text
}
