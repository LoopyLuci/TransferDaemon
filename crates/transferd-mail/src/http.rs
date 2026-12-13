//! A small HTTP/1.1 client over a loopback TCP stream.
//!
//! The overlay hands the app a local address for the server's service (or the user points it at a loopback
//! address), so this only ever speaks plain HTTP to 127.0.0.1: the overlay carries it end to end encrypted. It
//! writes one request with `Connection: close` and reads the whole answer, which keeps it small enough to audit and
//! adds no dependency.

use crate::error::{MailError, Result};
use serde_json::Value;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// An answer.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: String,
    /// The `Content-Disposition` header, if any.
    pub disposition: String,
    pub body: Vec<u8>,
}

impl Response {
    /// The body as JSON (`Null` when it is empty or not JSON).
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

fn clean(part: &str, what: &str) -> Result<()> {
    if part.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(MailError::Invalid(format!(
            "{what} has a space or control character"
        )));
    }
    Ok(())
}

/// One request. `body` is sent as JSON. The whole exchange must finish within `timeout`; the answer may not exceed
/// `max_body` bytes.
pub async fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
    timeout: Duration,
    max_body: usize,
) -> Result<Response> {
    clean(path, "the path")?;
    if let Some(b) = bearer {
        clean(b, "the token")?;
    }
    let payload = body.map(|b| b.to_string()).unwrap_or_default();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: application/json\r\nUser-Agent: transferd-mail\r\n");
    if let Some(b) = bearer {
        head.push_str(&format!("Authorization: Bearer {b}\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    head.push_str("\r\n");
    let exchange = async {
        let mut s = TcpStream::connect(addr)
            .await
            .map_err(|e| MailError::Offline(e.to_string()))?;
        let _ = s.set_nodelay(true);
        s.write_all(head.as_bytes())
            .await
            .map_err(|e| MailError::Offline(e.to_string()))?;
        s.write_all(payload.as_bytes())
            .await
            .map_err(|e| MailError::Offline(e.to_string()))?;
        let mut raw = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = s
                .read(&mut buf)
                .await
                .map_err(|e| MailError::Offline(e.to_string()))?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.len() > max_body + 16 * 1024 {
                return Err(MailError::Invalid(
                    "the answer is larger than allowed".into(),
                ));
            }
        }
        parse(&raw, max_body)
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| MailError::Offline("timed out".into()))?
}

fn parse(raw: &[u8], max_body: usize) -> Result<Response> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| MailError::Offline("the connection closed before an answer".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let rest = &raw[split + 4..];
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| MailError::Invalid("not an HTTP answer".into()))?;
    let mut content_type = String::new();
    let mut disposition = String::new();
    let mut chunked = false;
    let mut length: Option<usize> = None;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "content-type" => content_type = v.to_string(),
                "content-disposition" => disposition = v.to_string(),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                "content-length" => length = v.parse().ok(),
                _ => {}
            }
        }
    }
    let body = if chunked {
        dechunk(rest)?
    } else {
        match length {
            Some(n) if rest.len() >= n => rest[..n].to_vec(),
            Some(_) => return Err(MailError::Offline("the answer was cut short".into())),
            None => rest.to_vec(),
        }
    };
    if body.len() > max_body {
        return Err(MailError::Invalid(
            "the answer is larger than allowed".into(),
        ));
    }
    Ok(Response {
        status,
        content_type,
        disposition,
        body,
    })
}

fn dechunk(mut rest: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = rest
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| MailError::Offline("the answer was cut short".into()))?;
        let size_text = String::from_utf8_lossy(&rest[..eol]).to_string();
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| MailError::Invalid("a bad chunk size".into()))?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if rest.len() < size + 2 {
            return Err(MailError::Offline("the answer was cut short".into()));
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn a_chunked_answer_is_joined() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: application/json\r\n\r\n5\r\n{\"a\":\r\n3\r\n1}\n\r\n0\r\n\r\n";
        let r = parse(raw, 1000).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["a"], 1);
    }

    #[test]
    fn a_short_answer_is_an_offline_error_not_a_truncated_success() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{}";
        assert!(matches!(parse(raw, 1000), Err(MailError::Offline(_))));
        assert!(matches!(
            parse(b"HTTP/1.1 200 OK\r\n", 10),
            Err(MailError::Offline(_))
        ));
    }

    #[test]
    fn an_oversized_answer_is_refused() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n01234567890123456789";
        assert!(matches!(parse(raw, 10), Err(MailError::Invalid(_))));
    }

    #[test]
    fn header_injection_through_the_path_or_token_is_refused() {
        assert!(clean("/a\r\nX: y", "p").is_err());
        assert!(clean("tok en", "t").is_err());
        assert!(clean("/api/v1/ops/mail.list", "p").is_ok());
    }
}
