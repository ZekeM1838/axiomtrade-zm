//! Connecting to Axiom's WebSocket the way a browser does.
//!
//! # Why this exists
//!
//! `tokio-tungstenite` builds the upgrade request from an `http::Request`,
//! and the `http` crate stores every header name lowercase. Axiom's socket
//! host drops such a handshake with nginx's **444** (close, no response)
//! before it looks at the session. Measured against `socket8.axiom.trade`
//! with identical header values:
//!
//! ```text
//!   Title-Case names, no cookie        401  (reached the auth check)
//!   Title-Case names, session cookie   101  Switching Protocols
//!   lowercase names, either            444
//!   no browser User-Agent              444
//! ```
//!
//! So the upgrade request is written here by hand, with names exactly as a
//! browser sends them. The response is validated (101, and the
//! `Sec-WebSocket-Accept` proof), then the stream is handed to tungstenite
//! for the WebSocket protocol itself.
//!
//! Read-only in the same sense as the rest of `tape`: this opens a socket.
//! What may be sent on it is [`super::OutboundFrame`], and that is joins.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_native_tls::TlsStream;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::WebSocketStream;

/// The operator's browser: Safari 26.6.2 on macOS. The session being reused
/// was issued to it. Safari reports `Intel Mac OS X 10_15_7` on every Mac.
pub const SAFARI_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.6.2 Safari/605.1.15";

/// Largest response head accepted before giving up. A real one is ~300 bytes.
const MAX_HEAD: usize = 16 * 1024;

pub type AxiomSocket = WebSocketStream<TlsStream<TcpStream>>;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("network: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS: {0}")]
    Tls(#[from] native_tls::Error),
    /// The server answered, but not with 101.
    #[error("handshake refused: HTTP {status}")]
    Refused { status: u16 },
    #[error("malformed handshake response: {0}")]
    Malformed(&'static str),
    /// 101, but the accept key did not prove the server read our request.
    #[error("handshake accept key mismatch")]
    BadAccept,
}

/// The upgrade request, byte for byte. Header names are written exactly as
/// given — that is the whole point.
pub fn build_upgrade_request(host: &str, path: &str, key: &str, extra: &[(&str, &str)]) -> String {
    let mut req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {key}\r\n"
    );
    for (name, value) in extra {
        req.push_str(name);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    req
}

/// Status code and headers (names lowercased for lookup) from a response head.
pub fn parse_response_head(head: &str) -> Result<(u16, Vec<(String, String)>), ConnectError> {
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(ConnectError::Malformed("empty response"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(ConnectError::Malformed("no status code"))?;
    let headers = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Ok((status, headers))
}

/// Split a buffer at the end of the HTTP head. Anything after it is already
/// WebSocket data and must not be dropped.
fn split_head(buf: &[u8]) -> Option<(&[u8], &[u8])> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| (&buf[..i], &buf[i + 4..]))
}

/// Open `wss://{host}/` with browser-shaped headers and the given cookie.
pub async fn connect(host: &str, cookie: &str, user_agent: &str) -> Result<AxiomSocket, ConnectError> {
    let tcp = TcpStream::connect((host, 443)).await?;
    let tls = tokio_native_tls::TlsConnector::from(native_tls::TlsConnector::new()?);
    let mut stream = tls.connect(host, tcp).await?;

    let key = generate_key();
    let request = build_upgrade_request(
        host,
        "/",
        &key,
        &[
            ("Origin", "https://axiom.trade"),
            ("User-Agent", user_agent),
            ("Cache-Control", "no-cache"),
            ("Pragma", "no-cache"),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Cookie", cookie),
        ],
    );
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let (head, rest) = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            // nginx 444 closes without a byte. Say so rather than "EOF".
            return Err(ConnectError::Refused { status: 444 });
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some((h, r)) = split_head(&buf) {
            break (String::from_utf8_lossy(h).into_owned(), r.to_vec());
        }
        if buf.len() > MAX_HEAD {
            return Err(ConnectError::Malformed("response head too large"));
        }
    };

    let (status, headers) = parse_response_head(&head)?;
    if status != 101 {
        return Err(ConnectError::Refused { status });
    }
    let accept = headers.iter().find(|(k, _)| k == "sec-websocket-accept").map(|(_, v)| v.as_str());
    if accept != Some(derive_accept_key(key.as_bytes()).as_str()) {
        return Err(ConnectError::BadAccept);
    }

    Ok(WebSocketStream::from_partially_read(stream, rest, Role::Client, None).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_names_go_out_exactly_as_written() {
        let req = build_upgrade_request(
            "socket8.axiom.trade",
            "/",
            "dGhlIHNhbXBsZSBub25jZQ==",
            &[("User-Agent", "UA"), ("Cookie", "a=b")],
        );
        assert!(req.starts_with("GET / HTTP/1.1\r\nHost: socket8.axiom.trade\r\n"));
        for name in ["Connection:", "Upgrade:", "Sec-WebSocket-Version:", "Sec-WebSocket-Key:", "User-Agent:", "Cookie:"] {
            assert!(req.contains(&format!("\r\n{name} ")), "missing or recased: {name}");
        }
        assert!(!req.contains("user-agent"), "a lowercase name is what gets a 444");
        assert!(req.ends_with("\r\n\r\n"));
    }

    #[test]
    fn response_head_parses_status_and_headers() {
        let (status, headers) = parse_response_head(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: abc=",
        )
        .unwrap();
        assert_eq!(status, 101);
        assert!(headers.contains(&("sec-websocket-accept".into(), "abc=".into())));
        assert_eq!(parse_response_head("HTTP/1.1 444 <none>").unwrap().0, 444);
        assert!(parse_response_head("garbage").is_err());
    }

    /// RFC 6455 §1.3's worked example, so the accept check is known-correct.
    #[test]
    fn accept_key_matches_the_rfc_example() {
        assert_eq!(derive_accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn bytes_after_the_head_are_kept_for_the_websocket() {
        let buf = b"HTTP/1.1 101 OK\r\nA: b\r\n\r\n\x81\x05hello";
        let (head, rest) = split_head(buf).unwrap();
        assert_eq!(head, b"HTTP/1.1 101 OK\r\nA: b");
        assert_eq!(rest, b"\x81\x05hello", "a frame that arrived with the head must not be lost");
        assert!(split_head(b"HTTP/1.1 101 OK\r\n").is_none());
    }
}
