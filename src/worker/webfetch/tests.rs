use super::*;
use std::{
    fs,
    future::ready,
    io::{self, Write},
    net::{Ipv4Addr, Ipv6Addr},
    os::unix::fs::PermissionsExt,
};
use tokio::{io::AsyncWriteExt, net::TcpListener};

// Test the two sides of the documentation subnet boundaries. These synthetic
// "public" values only ever go to in-memory callbacks or a fake executable.
fn public_v4() -> IpAddr {
    Ipv4Addr::from_bits(Ipv4Addr::new(203, 0, 113, 255).to_bits() + 1).into()
}

fn public_v6() -> IpAddr {
    Ipv6Addr::from_bits("2001:db8::".parse::<Ipv6Addr>().unwrap().to_bits() - 1).into()
}

#[test]
fn public_unicast_only() {
    for addr in [
        "0.0.0.0",
        "0.255.255.255",
        "10.0.0.0",
        "10.255.255.255",
        "100.64.0.0",
        "100.100.100.200",
        "100.127.255.255",
        "127.0.0.1",
        "127.255.255.255",
        "169.254.0.0",
        "169.254.169.254",
        "172.16.0.0",
        "172.31.255.255",
        "192.0.0.0",
        "192.0.0.255",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.0.0",
        "198.18.0.0",
        "198.19.255.255",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.0",
        "239.255.255.255",
        "240.0.0.0",
        "255.255.255.255",
        "::",
        "::1",
        "::ffff:127.0.0.1",
        "::ffff:203.0.113.1",
        "::ffff:10.0.0.1",
        "::127.0.0.1",
        "64:ff9b::7f00:1",
        "fc00::",
        "fdff::1",
        "fe80::",
        "febf::1",
        "ff00::1",
        "ffff::1",
        "2001::1",
        "2001:1::1",
        "2001:2::1",
        "2001:3::1",
        "2001:4:112::1",
        "2001:10::1",
        "2001:20::1",
        "2001:1ff:ffff::1",
        "2001:db8::1",
        "2002::1",
        "2002:7f00:1::1",
        "3fff::1",
        "3fff:fff:ffff::1",
    ] {
        let ip = addr.parse().unwrap();
        assert!(!is_public_ip(ip), "{addr}");
        if let IpAddr::V4(v4) = ip {
            assert!(!is_public_ip(v4.to_ipv6_mapped().into()), "{addr}");
        }
    }
    let IpAddr::V4(v4) = public_v4() else {
        unreachable!()
    };
    // Classification only. Never resolve or connect to these addresses.
    for ip in [
        public_v4(),
        public_v6(),
        v4.to_ipv6_mapped().into(),
        "2001:200::1".parse().unwrap(),
        "2001:4860:4860::8888".parse().unwrap(),
        "2606:4700:4700::1111".parse().unwrap(),
        "2a00:1450:4001::1".parse().unwrap(),
        "3fff:1000::1".parse().unwrap(),
    ] {
        assert!(is_public_ip(ip), "{ip}");
    }
}

#[test]
fn urls_are_canonical_and_limited_to_web_ports() {
    let parse = |s| Url::parse(s).map_err(|_| InvalidUrl).and_then(validate_url);
    for url in [
        "https://example.test:443/p#fragment",
        "http://example.test:80/",
        "http://example.test:443/",
        "https://example.test:80/",
        "http://203.0.113.1/",
        "https://[2001:db8::1]/",
        "https://例子.test/",
    ] {
        assert!(parse(url).unwrap().fragment().is_none());
    }
    assert_eq!(
        parse("HTTP://EXAMPLE.TEST.:80/a#b").unwrap().as_str(),
        "http://example.test/a"
    );
    assert_eq!(
        parse("http://0x7f000001/").unwrap().host_str(),
        Some("127.0.0.1")
    );
    for url in [
        "",
        "/relative",
        "https://",
        "http://:80/",
        "file:///tmp/a",
        "ftp://example.test/",
        "http://a:b@example.test",
        "https://a@example.test",
        "http://:x@example.test",
        "http://example.test:0/",
        "http://example.test:8080/",
        "https://example.test:65536",
        "http://example.test:bad",
        "https://[bad]/",
        "https://a..b/",
        "http://*.test/",
        "http://-example.test/",
        "http://a_b.test/",
        "http://%2bexample.test/",
    ] {
        assert_eq!(parse(url), Err(InvalidUrl), "{url}");
    }
}

#[test]
fn html_skips_hidden_elements_and_decodes_entities_once() {
    let html = r#"<h1 data-value=">">标题</h1>
        <!-- <div>hidden</div> --><ScRiPt type="text/javascript">if (a < b) "hidden</scripted>"</SCRIPT>
        <style media='all'>hidden</style><noscript>hidden</noscript>
        <svg><text>hidden</text></svg>
        <template><template>hidden</template>hidden</template>
        <p>A&nbsp;&amp; <b>B</b>  <br/>C</p><div>😃</div>
        <table><tr><td>X</td><td>Y</td></tr></table>"#;
    assert_eq!(html_to_text(html), "标题\n\nA & B\nC\n\n😃\n\nX Y");
    assert_eq!(
        html_to_text("&lt;&gt;&quot;&#39;&apos;&#123;&#x1F600;&#X41;&amp;lt;"),
        "<>\"''{😀A&lt;"
    );
    assert_eq!(
        html_to_text("&#xD800; &bogus; &#99999999; &#; &"),
        "&#xD800; &bogus; &#99999999; &#; &"
    );
    for malformed in [
        "<",
        "a < b",
        "👋</",
        "a<!--",
        "<p a='>",
        "<script>hidden",
        "a<svg>hidden",
    ] {
        assert!(!html_to_text(malformed).contains("hidden"));
    }
}

#[tokio::test]
async fn final_headers_content_policy_and_charsets() {
    let wire = concat!(
        "HTTP/1.1 103 Early Hints\r\nLocation: /ignored\r\n\r\n",
        "HTTP/2 200\r\ncOnTeNt-TyPe: TEXT/HTML;\r\n Charset=\"windows-1252\"\r\n",
        "Content-Encoding: Identity\r\n\r\nLocation: /trailer\r\n",
    );
    let mut r = read_response(wire.as_bytes()).await.unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.location, None);
    assert_eq!(r.body, b"Location: /trailer\r\n");
    r.body = b"<p>caf\xe9</p>".to_vec();
    assert_eq!(decode(&r).unwrap(), ("text/html".into(), "café".into()));
    r.content_type = Some("application/xhtml+xml; charset=unknown".into());
    assert_eq!(decode(&r).unwrap().1, "caf�");
    r.content_type = None;
    assert_eq!(
        decode(&r).unwrap(),
        ("text/plain".into(), "<p>caf�</p>".into())
    );
    for ty in [
        "text/plain",
        "text/markdown",
        "text/csv",
        "application/json",
    ] {
        r.content_type = Some(ty.into());
        assert_eq!(decode(&r).unwrap().1, "<p>caf�</p>");
    }
    for ty in [
        "application/octet-stream",
        "image/svg+xml",
        "application/pdf",
        "text/",
        "text/plain, image/png",
    ] {
        r.content_type = Some(ty.into());
        assert_eq!(decode(&r), Err(UnsupportedContentType));
    }
    r.content_type = None;
    for encoding in ["gzip", "br", "identity, gzip"] {
        r.encoding = Some(encoding.into());
        assert_eq!(decode(&r), Err(UnsupportedEncoding));
    }
    for bad in [
        "",
        "bad status",
        "HTTP/1.1 200 OK\nContent-Encoding: gzip\nContent-Encoding: identity\n",
    ] {
        assert!(matches!(parse_headers(bad), Err(FetchFailed)));
    }
}

#[tokio::test]
async fn header_limit_includes_interim_blocks_and_requires_a_blank_line() {
    let interim = "HTTP/1.1 100 Continue\r\n\r\n";
    let start = "HTTP/2 200\nX-Test: ";
    let padding = MAX_HEADER_BYTES as usize - interim.len() - start.len() - 2;
    let exact = format!("{interim}{start}{}\n\nbody", "x".repeat(padding));
    assert_eq!(read_response(exact.as_bytes()).await.unwrap().body, b"body");
    for bad in [
        format!("{interim}{exact}"),
        interim.to_owned(),
        "HTTP/1.1 200 OK\r\n".to_owned(),
        "HTTP/2 302\nLocation: /a\nlocation: /b\n\n".to_owned(),
    ] {
        assert!(matches!(
            read_response(bad.as_bytes()).await,
            Err(FetchFailed)
        ));
    }
}

#[test]
fn utf8_output_budget_includes_all_labels_and_notice() {
    for (path, repeats, clipped) in [
        (1, 1, false),
        (1, 500, false),
        (2000, 1, false),
        (1, 1, true),
    ] {
        let url = Url::parse(&format!("https://example.test/{}", "x".repeat(path))).unwrap();
        let body = "界🍏".repeat(repeats);
        let r = Response {
            status: 206,
            truncated: clipped,
            body: body.as_bytes().to_vec(),
            ..Default::default()
        };
        let result = render(url.as_str(), &url, 0, r, 1024).unwrap();
        let text = result["text"].as_str().unwrap();
        let data = &result["structured"];
        let truncated = clipped || path > 1 || repeats > 1;
        assert!(text.len() <= 1024);
        assert!(text.contains(&format!("truncated: {truncated}\n[untrusted web content]")));
        assert_eq!(text.ends_with("[truncated]"), truncated);
        let prefix = text
            .split_once("\n---\n")
            .unwrap()
            .1
            .trim_end_matches("\n[truncated]");
        assert!(body.starts_with(prefix));
        assert_eq!(data["truncated"], truncated);
        assert_eq!(data["bytes_received"], body.len());
        assert_eq!(data["text_bytes"], prefix.len());
        assert_eq!(data["final_url"], url.as_str());
    }
}

const START: &str = "https://example.test/a/b";

fn reply(status: u16, location: Option<&str>) -> Response {
    Response {
        status,
        location: location.map(String::from),
        ..Default::default()
    }
}

#[tokio::test]
async fn prefers_first_public_ipv4_and_falls_back_to_ipv6() {
    let v4 = public_v4();
    let v6 = public_v6();
    let other_v4 = Ipv4Addr::new(203, 0, 114, 1).into();
    for (addresses, expected) in [
        (vec![v6, v4, other_v4], v4),
        (vec![v4, v6], v4),
        (vec![v6], v6),
    ] {
        fetch(
            START,
            1024,
            |_, _| ready(Ok(addresses.clone())),
            |_, ip, _| {
                assert_eq!(ip, expected);
                ready(Ok(reply(200, None)))
            },
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn validates_and_pins_each_hop_even_on_the_same_host() {
    let mut answers = [public_v4(), public_v6()].into_iter();
    let mut seen = Vec::new();
    let result = fetch(
        START,
        1024,
        |host, port| {
            assert_eq!(host, "example.test");
            assert_eq!(port, 443);
            ready(Ok(vec![answers.next().unwrap()]))
        },
        |url, ip, deadline| {
            seen.push((url.to_string(), ip, deadline));
            ready(Ok(if seen.len() == 1 {
                reply(302, Some("../end#section"))
            } else {
                reply(200, None)
            }))
        },
    )
    .await
    .unwrap();
    assert_eq!(seen.len(), 2);
    let deadline = seen[0].2;
    assert_eq!(seen[0], (START.into(), public_v4(), deadline));
    assert_eq!(
        seen[1],
        ("https://example.test/end".into(), public_v6(), deadline)
    );
    assert_eq!(result["structured"]["redirects"], 1);
}

#[tokio::test]
async fn dns_fails_closed_including_rebinding() {
    let local = Ipv4Addr::LOCALHOST.into();
    for (answer, error) in [
        (Err(FetchFailed), FetchFailed),
        (Ok(vec![]), FetchFailed),
        (Ok(vec![public_v4(), local]), BlockedTarget),
        (Ok(vec![local, public_v6()]), BlockedTarget),
    ] {
        let result = fetch(
            START,
            1024,
            |_, _| ready(answer.clone()),
            |_, _, _| -> std::future::Ready<_> { panic!("must not fetch") },
        )
        .await;
        assert_eq!(result, Err(error));
    }
    let mut dns = [public_v4(), local].into_iter();
    let result = fetch(
        START,
        1024,
        |_, _| ready(Ok(vec![dns.next().unwrap()])),
        |_, _, _| ready(Ok(reply(307, Some("/other")))),
    )
    .await;
    assert_eq!(result, Err(BlockedTarget));
}

#[tokio::test]
async fn redirects_cannot_reach_restricted_literals() {
    for target in [
        "http://127.0.0.1/",
        "//10.0.0.1/",
        "https://172.16.0.1/",
        "https://192.168.0.1/",
        "http://100.100.100.200/",
        "http://169.254.169.254/",
        "http://[::1]/",
        "https://[2001:db8::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://2130706433/",
    ] {
        let result = fetch(
            START,
            1024,
            |_, _| ready(Ok(vec![public_v4()])),
            |url, _, _| {
                assert_eq!(url.as_str(), START);
                ready(Ok(reply(303, Some(target))))
            },
        )
        .await;
        assert_eq!(result, Err(BlockedTarget), "{target}");
    }
}

#[tokio::test]
async fn redirect_limit_loops_locations_and_http_errors() {
    for (status, location, error) in [
        (301, None, FetchFailed),
        (302, Some(""), FetchFailed),
        (307, Some("#anchor"), FetchFailed),
        (308, Some("http://["), FetchFailed),
        (302, Some("file:///tmp/a"), FetchFailed),
        (303, Some("//example.test:88"), FetchFailed),
        (300, Some("/next"), HttpStatus),
        (304, None, HttpStatus),
        (404, None, HttpStatus),
        (500, None, HttpStatus),
    ] {
        let result = fetch(
            START,
            1024,
            |_, _| ready(Ok(vec![public_v4()])),
            |_, _, _| ready(Ok(reply(status, location))),
        )
        .await;
        assert_eq!(result, Err(error));
    }
    for hops in [5, 6] {
        let mut calls = 0;
        let result = fetch(
            START,
            1024,
            |_, _| ready(Ok(vec![public_v4()])),
            |_, _, _| {
                calls += 1;
                ready(Ok(if calls <= hops {
                    reply(301, Some(&format!("/{calls}")))
                } else {
                    reply(204, None)
                }))
            },
        )
        .await;
        assert_eq!(calls, 6);
        if hops == 5 {
            assert_eq!(result.unwrap()["structured"]["redirects"], 5);
        } else {
            assert_eq!(result, Err(FetchFailed));
        }
    }
}

#[tokio::test]
async fn fake_curl_checks_arguments_exit_codes_and_kill_on_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("curl");
    fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
test "$1" = --disable
test "$2" = --globoff
test "$HOME" = /tmp
if env | grep -iE '^(http|https|all)_proxy='; then exit 1; fi
printf '%s\n' "$@" > "$0.args"
while [ "$1" != -- ]; do
    case "$1" in
        -D) shift; test "$1" = - ;;
        --resolve) shift; pin=$1 ;;
        --max-filesize|--location|-L) exit 1 ;;
    esac
    shift
done
test "$pin" = "example.test:80:[{ip}]"
case "$2" in
    */header) printf 'HTTP/1.1 200 OK\r\nX-Huge: '; exec cat /dev/zero ;;
    */interim) printf 'HTTP/1.1 100 Continue\r\n\r\nHTTP/2 200\n\nhello'; exit 0 ;;
    */length) printf 'HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n'; exec head -c {size} /dev/zero ;;
    */no-headers) exit 28 ;;
esac
printf 'HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n'
case "$2" in
    https://example.test:80/ok) printf 'hello' ;;
    */large) exec yes x ;;
    */exact) exec head -c {body_limit} /dev/zero ;;
    */prefix) printf 'abc'; exit 63 ;;
    */empty) exit 63 ;;
    */timeout) head -c {body_limit} /dev/zero; exit 28 ;;
    */wait) exec sleep 10 ;;
    *) printf 'error' >&2; exit 7 ;;
esac
"#,
            size = MAX_BODY_BYTES + 1,
            body_limit = MAX_BODY_BYTES,
            ip = public_v6()
        ),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let run = async |path: &str, duration| {
        let url = Url::parse(&format!("https://example.test:80/{path}")).unwrap();
        fetch_once(&program, &url, public_v6(), Instant::now() + duration).await
    };
    let limit = Duration::from_secs(4);
    let r = run("ok", limit).await.unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"hello");
    assert!(!r.truncated);
    let args = fs::read_to_string(dir.path().join("curl.args")).unwrap();
    for pair in [
        "--silent\n--show-error\n",
        "--no-buffer\n",
        "--noproxy\n*\n",
        "--proto\n=http,https\n",
        "--proto-redir\n=http,https\n",
        "--connect-timeout\n5\n",
        "--max-time\n",
        "-D\n-\n",
        "-H\nAccept: text/html,",
        "-H\nAccept-Encoding: identity\n",
        "--\nhttps://example.test:80/ok\n",
    ] {
        assert!(args.contains(pair), "{args}");
    }
    let max_time: f64 = args
        .split_once("--max-time\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(max_time > 0.0 && max_time <= limit.as_secs_f64());
    assert_eq!(run("interim", limit).await.unwrap().body, b"hello");
    let r = run("exact", limit).await.unwrap();
    assert!(!r.truncated);
    assert_eq!(r.body.len(), MAX_BODY_BYTES);
    for path in ["large", "length"] {
        let r = run(path, limit).await.unwrap();
        assert!(r.truncated);
        assert_eq!(r.body.len(), MAX_BODY_BYTES);
        let result = render(START, &Url::parse(START).unwrap(), 0, r, 1024).unwrap();
        assert_eq!(result["structured"]["bytes_received"], MAX_BODY_BYTES);
        assert_eq!(result["structured"]["truncated"], true);
    }
    assert!(matches!(run("header", limit).await, Err(FetchFailed)));
    assert!(matches!(run("prefix", limit).await, Err(FetchFailed)));
    assert!(matches!(run("empty", limit).await, Err(FetchFailed)));
    assert!(matches!(run("failed", limit).await, Err(FetchFailed)));
    assert!(matches!(run("timeout", limit).await, Err(Timeout)));
    assert!(matches!(run("no-headers", limit).await, Err(Timeout)));
    assert!(matches!(
        run("wait", Duration::from_millis(200)).await,
        Err(Timeout)
    ));
}

#[tokio::test]
async fn curl_pinned_to_loopback_reads_headers_and_bounds_body() {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            writeln!(io::stderr().lock(), "TCP bind denied ({e}). Skipping real loopback curl; fake curl covers arguments, exit codes and body cutoff.").unwrap();
            return;
        }
        Err(e) => panic!("TCP bind failed: {e}"),
    };
    let port = listener.local_addr().unwrap().port();
    // This exercises only the transport. Use a reserved name, a loopback
    // pin and an ephemeral port, bypassing the public target policy.
    let url = Url::parse(&format!("http://example.test:{port}/page")).unwrap();
    let server = tokio::spawn(async move {
        for n in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(socket.read_buf(&mut request).await.unwrap() > 0);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request.contains(&format!("Host: example.test:{port}\r\n")));
            assert!(request.contains("Accept-Encoding: identity\r\n"));
            let reply = match n {
                0 => {
                    "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Type: text/plain\r\nContent-Length: 99999999\r\n\r\n"
                }
                1 => "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
                2 => {
                    "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2097153\r\n\r\n"
                }
                _ => "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort",
            };
            socket.write_all(reply.as_bytes()).await.unwrap();
            if n == 0 {
                // The redirect must be followed without waiting for its body.
                let mut byte = [0];
                assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
            } else if n == 1 || n == 2 {
                socket
                    .write_all(&vec![b'x'; MAX_BODY_BYTES + 1])
                    .await
                    .unwrap();
            }
        }
    });
    let run = async || {
        fetch_once(
            Path::new("curl"),
            &url,
            Ipv4Addr::LOCALHOST.into(),
            Instant::now() + Duration::from_secs(4),
        )
        .await
    };
    let r = run().await.unwrap();
    assert_eq!(r.status, 302);
    assert_eq!(r.location.as_deref(), Some("/next"));
    assert_eq!(r.content_type.as_deref(), Some("text/plain"));
    assert!(r.body.is_empty());
    for _ in 0..2 {
        let r = run().await.unwrap();
        assert_eq!(r.status, 200);
        assert!(r.truncated);
        assert_eq!(r.body.len(), MAX_BODY_BYTES);
        assert!(r.body.iter().all(|&b| b == b'x'));
    }
    assert!(matches!(run().await, Err(FetchFailed)));
    server.await.unwrap();
}
