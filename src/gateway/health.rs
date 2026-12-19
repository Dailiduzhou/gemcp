use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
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
    let timeout = Duration::from_secs(3);
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    probe(&stream, &stream)
}

fn probe(mut request: impl Write, response: impl Read) -> Result<(), GatewayError> {
    request.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = String::new();
    BufReader::new(response).take(1024).read_line(&mut status)?;
    if status.starts_with("HTTP/1.1 200") {
        Ok(())
    } else {
        Err(GatewayError::Unhealthy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_sends_exact_request_and_checks_only_the_status_line() {
        let mut request = Vec::new();
        probe(&mut request, &b"HTTP/1.1 200 OK\r\n\r\nok"[..]).unwrap();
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
                probe(std::io::sink(), reply.as_bytes()),
                Err(GatewayError::Unhealthy)
            ));
        }
    }
}
