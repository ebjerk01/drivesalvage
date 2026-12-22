// SPDX-License-Identifier: GPL-3.0-or-later
//! A minimal HTTP/1.0 GET over plain TCP, for the opt-in AccurateRip lookup.
//! No redirects, no proxies, bounded size and time.
//!
//! Provenance: RFC 1945 (HTTP/1.0) request and status line; original code.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Largest response body accepted.
pub const MAX_BODY: usize = 1 << 20;

/// `(host, port, path)` of an `http://` URL.
pub fn split_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("{url}: only http:// URLs"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| format!("{url}: bad port"))?),
        None => (hostport, 80),
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
    {
        return Err(format!("{url}: bad host"));
    }
    if path.chars().any(|c| c.is_control() || c == ' ') {
        return Err(format!("{url}: bad path"));
    }
    Ok((host.to_string(), port, path.to_string()))
}

/// GETs `url`. Returns the status code and the body.
pub fn get(url: &str, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    let (host, port, path) = split_url(url)?;
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("{host} has no address"))?;
    let mut s = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("cannot connect to {host}: {e}"))?;
    s.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: drivesalvage/{}\r\nConnection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    s.write_all(req.as_bytes())
        .map_err(|e| format!("cannot send the request: {e}"))?;
    let mut buf = Vec::new();
    s.take((MAX_BODY + 16 * 1024) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read the response: {e}"))?;
    parse_response(&buf)
}

/// Splits a raw response into status and body.
pub fn parse_response(buf: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no complete HTTP header")?;
    let head = String::from_utf8_lossy(&buf[..end]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or("bad HTTP status line")?;
    let body = &buf[end + 4..];
    if body.len() > MAX_BODY {
        return Err("response too large".into());
    }
    if head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:")
            && l.to_ascii_lowercase().contains("chunked")
    }) {
        return Err("chunked responses are not supported".into());
    }
    Ok((status, body.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn urls_and_responses() {
        assert_eq!(
            split_url("http://www.accuraterip.com/accuraterip/a/b/c/x.bin").unwrap(),
            (
                "www.accuraterip.com".into(),
                80,
                "/accuraterip/a/b/c/x.bin".into()
            )
        );
        assert_eq!(
            split_url("http://h:8080").unwrap(),
            ("h".into(), 8080, "/".into())
        );
        assert!(split_url("https://x/").is_err());
        assert!(split_url("http://a b/").is_err());
        assert_eq!(
            parse_response(b"HTTP/1.1 404 Not Found\r\nX: y\r\n\r\n").unwrap(),
            (404, vec![])
        );
        assert!(parse_response(b"HTTP/1.1 200").is_err());
    }

    #[test]
    fn get_from_a_local_server() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut req = [0u8; 1024];
            let n = c.read(&mut req).unwrap();
            let text = String::from_utf8_lossy(&req[..n]).to_string();
            c.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nabc")
                .unwrap();
            text
        });
        let (code, body) = get(
            &format!("http://127.0.0.1:{port}/p/q.bin"),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!((code, body.as_slice()), (200, &b"abc"[..]));
        let req = h.join().unwrap();
        assert!(req.starts_with("GET /p/q.bin HTTP/1.0\r\n"));
    }
}
