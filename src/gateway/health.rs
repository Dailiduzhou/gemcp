use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

use crate::error::GatewayError;
use actix_web::HttpResponse;

pub async fn healthz() -> HttpResponse {
    HttpResponse::Ok()
        .content_type("text/plain; charset=utf-8")
        .insert_header(("Cache-Control", "no-store"))
        .body("ok")
}

pub fn healthcheck(addr: SocketAddr) -> Result<(), GatewayError> {
    let budget = Duration::from_secs(2);
    let deadline = Instant::now() + budget;
    let stream = TcpStream::connect_timeout(&addr, remaining(deadline)?)?;
    probe(
        deadline,
        |buf, left| {
            stream.set_write_timeout(Some(left))?;
            (&stream).write(buf)
        },
        |buf, left| {
            stream.set_read_timeout(Some(left))?;
            (&stream).read(buf)
        },
    )
}

fn probe(
    deadline: Instant,
    mut write: impl FnMut(&[u8], Duration) -> io::Result<usize>,
    read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
) -> Result<(), GatewayError> {
    let mut request = REQUEST;
    while !request.is_empty() {
        let n = write(request, remaining(deadline)?)?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero).into());
        }
        request = &request[n..];
    }
    read_status(deadline, read)
}

const REQUEST: &[u8] = b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(left)
    }
}

fn read_status(
    deadline: Instant,
    mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
) -> Result<(), GatewayError> {
    let mut buf = [0; 1024];
    let mut used = 0;
    while used < buf.len() {
        let n = read(&mut buf[used..], remaining(deadline)?)?;
        remaining(deadline)?;
        if n == 0 {
            break;
        }
        if let Some(i) = buf[used..used + n].iter().position(|&b| b == b'\n') {
            let line = &buf[..used + i];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line == b"HTTP/1.1 200" || line.starts_with(b"HTTP/1.1 200 ") {
                return Ok(());
            }
            break;
        }
        used += n;
    }
    Err(GatewayError::Unhealthy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_bytes(mut request: impl Write, mut response: impl Read) -> Result<(), GatewayError> {
        probe(
            Instant::now() + Duration::from_secs(2),
            |buf, _| request.write(buf),
            |buf, _| response.read(buf),
        )
    }

    #[test]
    fn probe_sends_exact_request_and_checks_only_the_status_line() {
        let mut request = Vec::new();
        probe_bytes(&mut request, &b"HTTP/1.1 200 OK\r\n\r\nok"[..]).unwrap();
        assert_eq!(
            request,
            b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        );
        for reply in [
            "",
            "HTTP/1.0 200 OK\r\n",
            "HTTP/1.1 500 Error\r\n\r\nHTTP/1.1 200",
        ] {
            assert!(matches!(
                probe_bytes(std::io::sink(), reply.as_bytes()),
                Err(GatewayError::Unhealthy)
            ));
        }
    }

    #[test]
    fn status_requires_exact_code_and_bounded_complete_line() {
        for line in ["HTTP/1.1 200 OK\r\n", "HTTP/1.1 200\r\n", "HTTP/1.1 200\n"] {
            probe_bytes(io::sink(), line.as_bytes()).unwrap();
        }
        for line in [
            "HTTP/1.1 2000 OK\r\n",
            "HTTP/1.1 200abc\r\n",
            "HTTP/1.0 200 OK\r\n",
            "HTTP/1.1 200 OK",
            "HTTP/1.1 200\r",
            &format!("HTTP/1.1 200 {}\n", "x".repeat(1024)),
        ] {
            assert!(matches!(
                probe_bytes(io::sink(), line.as_bytes()),
                Err(GatewayError::Unhealthy)
            ));
        }
    }

    #[test]
    fn slow_drip_exhausts_one_deadline() {
        let mut bytes = &b"HTTP/1.1 200 OK\r\n"[..];
        let result = read_status(Instant::now() + Duration::from_millis(30), |buf, _| {
            std::thread::sleep(Duration::from_millis(5));
            bytes.read(&mut buf[..1])
        });
        assert!(matches!(result, Err(GatewayError::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
        assert!(!bytes.is_empty());
    }
}
