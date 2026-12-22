// SPDX-License-Identifier: GPL-3.0-or-later
//! HTTP GET for the opt-in AccurateRip lookup, through the workspace's one
//! network client (`drivesalvage-net`: HTTP/1.1, HTTPS with the system's CA
//! certificates, bounded size and time).
//!
//! Provenance: original code; a thin wrapper over `drivesalvage-net` (RFC
//! 9110/9112).

use std::time::Duration;

/// Largest response body accepted.
pub const MAX_BODY: usize = 1 << 20;

/// GETs `url` (`http://` or `https://`). Returns the status code and the
/// body.
pub fn get(url: &str, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    let o = drivesalvage_net::Options {
        timeout,
        max_body: MAX_BODY,
        ..Default::default()
    };
    let r = drivesalvage_net::get(url, &o)?;
    Ok((r.status, r.body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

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
        assert!(req.starts_with("GET /p/q.bin HTTP/1.1\r\n"));
        assert!(get("ftp://x/", Duration::from_secs(1)).is_err());
    }
}
