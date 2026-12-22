// SPDX-License-Identifier: GPL-3.0-or-later
//! HTTP/1.1 requests (one per connection, `Connection: close`).
//!
//! Provenance: original code after RFC 9112 (message syntax 2-4, message
//! body length 6.3, chunked transfer coding 7.1) and RFC 9110 (redirection
//! 15.4: 301, 302, 303, 307 and 308 are followed for GET only).

use std::io::{BufRead, BufReader, Read, Write};
use std::time::Duration;

use crate::tls::{self, Stream};
use crate::url::Url;
use crate::Result;

/// Largest response header block.
pub const MAX_HEAD: usize = 64 * 1024;

/// How requests are made.
#[derive(Debug, Clone)]
pub struct Options {
    /// Time limit for connecting and for each read or write.
    pub timeout: Duration,
    /// `User-Agent` header.
    pub user_agent: String,
    /// Largest body accepted.
    pub max_body: usize,
    /// Redirects followed (GET only).
    pub max_redirects: u8,
    /// Extra trusted CA certificates (DER), for local test servers.
    pub extra_roots: Vec<Vec<u8>>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            timeout: Duration::from_secs(20),
            user_agent: format!("drivesalvage/{}", env!("CARGO_PKG_VERSION")),
            max_body: 4 << 20,
            max_redirects: 5,
            extra_roots: Vec::new(),
        }
    }
}

/// A response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Header names in lower case, in order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The URL that answered (after redirects).
    pub url: String,
}

impl Response {
    /// The first header with this (case-insensitive) name.
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    /// 2xx.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// `GET url`, following redirects.
pub fn get(url: &str, opts: &Options) -> Result<Response> {
    request("GET", url, &[], None, opts)
}

/// `POST url` with a body; redirects are not followed.
pub fn post(url: &str, headers: &[(&str, &str)], body: &[u8], opts: &Options) -> Result<Response> {
    request("POST", url, headers, Some(body), opts)
}

/// Any request. Header values are sent as given and never appear in errors.
pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    opts: &Options,
) -> Result<Response> {
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(format!("bad HTTP method {method:?}"));
    }
    for (n, v) in headers {
        if n.is_empty()
            || !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(format!("bad request header {n:?}"));
        }
    }
    let mut u = Url::parse(url)?;
    let mut hops = 0;
    loop {
        let r = once(method, &u, headers, body, opts)?;
        let redirect = matches!(r.status, 301 | 302 | 303 | 307 | 308) && method == "GET";
        let Some(loc) = r.header("location").filter(|_| redirect) else {
            return Ok(r);
        };
        if hops >= opts.max_redirects {
            return Err(format!("{}: too many redirects", u.host));
        }
        let next = u.join(loc)?;
        if u.https && !next.https {
            return Err(format!(
                "{}: refused a redirect from https to plain http",
                u.host
            ));
        }
        u = next;
        hops += 1;
    }
}

fn once(
    method: &str,
    u: &Url,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    opts: &Options,
) -> Result<Response> {
    let tcp = tls::connect(&u.host, u.port, opts.timeout)?;
    let mut s = if u.https {
        tls::tls_connect(&u.host, tcp, &opts.extra_roots)?
    } else {
        Stream::Plain(tcp)
    };
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nConnection: close\r\n",
        u.target,
        u.host_header(),
        opts.user_agent
    );
    for (n, v) in headers {
        req.push_str(&format!("{n}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    let host = &u.host;
    s.write_all(req.as_bytes())
        .and_then(|_| s.write_all(body.unwrap_or_default()))
        .and_then(|_| s.flush())
        .map_err(|e| format!("{host}: cannot send the request: {e}"))?;
    let mut r = read_response(&mut s, method == "HEAD", opts.max_body)
        .map_err(|e| format!("{host}: {e}"))?;
    r.url = u.as_string();
    Ok(r)
}

/// Reads a response from `s`: the head, then the body by its length rule.
pub fn read_response(s: &mut dyn Read, head_only: bool, max_body: usize) -> Result<Response> {
    let mut r = BufReader::new(s);
    let mut head = Vec::new();
    loop {
        let n = (&mut r)
            .take((MAX_HEAD + 1 - head.len()) as u64)
            .read_until(b'\n', &mut head)
            .map_err(|e| format!("cannot read the response: {e}"))?;
        if n == 0 {
            return Err("the connection closed before a complete response header".into());
        }
        if head.len() > MAX_HEAD {
            return Err("response header too large".into());
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
    }
    let (status, headers) = parse_head(&head)?;
    let get = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.as_str())
    };
    let no_body = head_only || (100..200).contains(&status) || status == 204 || status == 304;
    let body = if no_body {
        Vec::new()
    } else if get("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked")) {
        read_chunked(&mut r, max_body)?
    } else if let Some(cl) = get("content-length") {
        let n: usize = cl
            .trim()
            .parse()
            .map_err(|_| "bad Content-Length in the response")?;
        if n > max_body {
            return Err("response too large".into());
        }
        let mut b = vec![0u8; n];
        r.read_exact(&mut b)
            .map_err(|e| format!("the response ended early: {e}"))?;
        b
    } else {
        let mut b = Vec::new();
        match (&mut r).take(max_body as u64 + 1).read_to_end(&mut b) {
            Ok(_) => {}
            // A TLS peer that closes without close_notify: the body ends here.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(format!("cannot read the response: {e}")),
        }
        if b.len() > max_body {
            return Err("response too large".into());
        }
        b
    };
    Ok(Response {
        status,
        headers,
        body,
        url: String::new(),
    })
}

/// Status code and headers (names lower-cased) of a response head.
pub fn parse_head(head: &[u8]) -> Result<(u16, Vec<(String, String)>)> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err("not an HTTP/1.x response".into());
    }
    let status = parts
        .next()
        .filter(|c| c.len() == 3)
        .and_then(|c| c.parse::<u16>().ok())
        .filter(|c| (100..600).contains(c))
        .ok_or("bad HTTP status line")?;
    let mut headers = Vec::new();
    for l in lines {
        if l.is_empty() {
            break;
        }
        let (n, v) = l.split_once(':').ok_or("bad response header line")?;
        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_owned()));
    }
    Ok((status, headers))
}

fn read_line(r: &mut dyn BufRead, what: &str) -> Result<String> {
    let mut line = Vec::new();
    r.take(4096)
        .read_until(b'\n', &mut line)
        .map_err(|e| format!("cannot read the {what}: {e}"))?;
    if !line.ends_with(b"\n") {
        return Err(format!("bad {what}"));
    }
    Ok(String::from_utf8_lossy(&line).trim().to_owned())
}

/// Decodes a chunked body (RFC 9112 7.1); trailers are read and dropped.
pub fn read_chunked(r: &mut dyn BufRead, max_body: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = read_line(r, "chunk size")?;
        let hex = line.split(';').next().unwrap_or("").trim();
        let n = usize::from_str_radix(hex, 16).map_err(|_| "bad chunk size")?;
        if n == 0 {
            // Trailer fields up to the empty line.
            for _ in 0..100 {
                if read_line(r, "trailer")?.is_empty() {
                    return Ok(body);
                }
            }
            return Err("too many trailer fields".into());
        }
        if body.len().saturating_add(n) > max_body {
            return Err("response too large".into());
        }
        let at = body.len();
        body.resize(at + n, 0);
        r.read_exact(&mut body[at..])
            .map_err(|e| format!("the response ended early: {e}"))?;
        if !read_line(r, "chunk end")?.is_empty() {
            return Err("bad chunk end".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    /// Serves each canned response to one connection, returning the requests.
    fn serve(responses: Vec<Vec<u8>>) -> (u16, thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = thread::spawn(move || {
            let mut seen = Vec::new();
            for resp in responses {
                let (mut c, _) = l.accept().unwrap();
                seen.push(read_request(&mut c));
                c.write_all(&resp).unwrap();
            }
            seen
        });
        (port, h)
    }

    fn read_request(c: &mut dyn Read) -> String {
        let mut r = BufReader::new(c);
        let mut text = String::new();
        let mut len = 0usize;
        loop {
            let mut l = String::new();
            r.read_line(&mut l).unwrap();
            if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            text.push_str(&l);
            if l == "\r\n" || l.is_empty() {
                break;
            }
        }
        let mut b = vec![0u8; len];
        r.read_exact(&mut b).unwrap();
        text.push_str(&String::from_utf8_lossy(&b));
        text
    }

    #[test]
    fn get_post_chunked_and_redirect() {
        let (port, h) = serve(vec![
            b"HTTP/1.1 302 Found\r\nLocation: /b\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n2\r\nde\r\n0\r\nT: 1\r\n\r\n"
                .to_vec(),
            b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok".to_vec(),
            b"HTTP/1.0 200 OK\r\n\r\nto the end".to_vec(),
        ]);
        let base = format!("http://127.0.0.1:{port}");
        let o = Options::default();
        let r = get(&format!("{base}/a"), &o).unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"abcde"[..]));
        assert!(r.url.ends_with("/b"));
        let r = post(
            &format!("{base}/p"),
            &[("Content-Type", "application/json")],
            b"{}",
            &o,
        )
        .unwrap();
        assert_eq!((r.status, r.body.as_slice()), (201, &b"ok"[..]));
        assert!(r.ok());
        let r = get(&base, &o).unwrap();
        assert_eq!(r.body, b"to the end");
        let seen = h.join().unwrap();
        assert!(seen[0].starts_with("GET /a HTTP/1.1\r\n"));
        assert!(seen[0].contains(&format!("Host: 127.0.0.1:{port}\r\n")));
        assert!(seen[1].starts_with("GET /b HTTP/1.1\r\n"));
        assert!(seen[2].starts_with("POST /p HTTP/1.1\r\n"));
        assert!(seen[2].contains("Content-Type: application/json\r\n"));
        assert!(seen[2].ends_with("\r\n\r\n{}"));
    }

    #[test]
    fn limits_and_refusals() {
        let (port, h) = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec(),
            b"HTTP/1.1 301 Moved\r\nLocation: /\r\n\r\n".to_vec(),
            b"HTTP/1.1 301 Moved\r\nLocation: /\r\n\r\n".to_vec(),
        ]);
        let base = format!("http://127.0.0.1:{port}/secret-token");
        let o = Options {
            max_body: 10,
            max_redirects: 1,
            ..Options::default()
        };
        let e = get(&base, &o).unwrap_err();
        assert!(e.contains("too large") && !e.contains("secret"), "{e}");
        let e = get(&base, &o).unwrap_err();
        assert!(
            e.contains("too many redirects") && !e.contains("secret"),
            "{e}"
        );
        h.join().unwrap();
        assert!(request("GET", &base, &[("X", "a\r\nB: c")], None, &o).is_err());
        assert!(request("get", &base, &[], None, &o).is_err());
    }

    #[test]
    fn https_with_a_local_ca() {
        let ca = tls::testing::TestCa::new();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = thread::scope(|sc| {
            let h = sc.spawn(|| {
                let (c, _) = l.accept().unwrap();
                let mut s = ca.accept(c);
                let req = read_request(&mut s);
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                    .unwrap();
                s.conn.send_close_notify();
                let _ = s.flush();
                req
            });
            let o = Options {
                extra_roots: vec![ca.root_der.clone()],
                ..Options::default()
            };
            let r = get(&format!("https://localhost:{port}/x"), &o).unwrap();
            assert_eq!(r.body, b"hello");
            h.join().unwrap()
        });
        assert!(h.starts_with("GET /x HTTP/1.1"));
        // Without the test CA the certificate is refused.
        let h2 = thread::spawn(move || {
            let (c, _) = l.accept().unwrap();
            let mut s = ca.accept(c);
            let mut b = [0u8; 16];
            let _ = s.read(&mut b);
        });
        let e = get(&format!("https://localhost:{port}/x"), &Options::default()).unwrap_err();
        assert!(e.contains("secure connection failed"), "{e}");
        h2.join().unwrap();
    }

    #[test]
    fn hostile_responses_do_not_panic() {
        let base: &[u8] =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let mut seed = 0x1234_5678u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for i in 0..3000 {
            let mut b = base.to_vec();
            match i % 3 {
                0 => b.truncate(rnd() as usize % base.len()),
                1 => {
                    let p = rnd() as usize % b.len();
                    b[p] ^= 1 << (rnd() % 8);
                }
                _ => {
                    let p = rnd() as usize % b.len();
                    b[p] = rnd() as u8;
                }
            }
            let _ = read_response(&mut &b[..], false, 1 << 16);
        }
        assert!(read_response(
            &mut &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n"[..],
            false,
            100
        )
        .is_err());
        assert!(read_response(
            &mut &b"HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n"[..],
            false,
            100
        )
        .is_err());
        assert!(read_response(&mut &b"SSH-2.0\r\n\r\n"[..], false, 100).is_err());
    }
}
