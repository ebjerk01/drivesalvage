// SPDX-License-Identifier: GPL-3.0-or-later
//! A generic webhook: the alert as JSON, POSTed to a URL.
//!
//! Provenance: original code; RFC 8259 (JSON), RFC 6750 2.1 (bearer token
//! in the `Authorization` header).

use crate::config::{Secrets, Webhook};
use crate::event::Alert;
use crate::Result;

/// POSTs `alert.to_json()` to the configured URL.
pub fn send(alert: &Alert, c: &Webhook, s: &Secrets, extra_roots: &[Vec<u8>]) -> Result<String> {
    if c.url.is_empty() {
        return Err("webhook: set a URL first (webhook.url)".into());
    }
    // The URL may hold a token: errors name only its host.
    let host = drivesalvage_net::Url::parse(&c.url)
        .map_err(|e| format!("webhook URL: {e}"))?
        .host;
    let auth = s.webhook_token.as_ref().map(|t| format!("Bearer {t}"));
    let mut headers = vec![("Content-Type", "application/json")];
    if let Some(a) = &auth {
        headers.push(("Authorization", a.as_str()));
    }
    let opts = drivesalvage_net::Options {
        extra_roots: extra_roots.to_vec(),
        max_body: 64 * 1024,
        ..Default::default()
    };
    let r = drivesalvage_net::post(
        &c.url,
        &headers,
        alert.to_json().to_string().as_bytes(),
        &opts,
    )
    .map_err(|e| format!("webhook: {e}"))?;
    if r.ok() {
        Ok(format!("delivered to {host} (HTTP {})", r.status))
    } else {
        Err(format!("webhook: {host} answered HTTP {}", r.status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver;

    #[test]
    fn posts_the_alert_as_json() {
        let (port, h) = testserver::http(vec![
            "HTTP/1.1 204 No Content\r\n\r\n",
            "HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n",
        ]);
        let c = Webhook {
            enabled: true,
            url: format!("http://127.0.0.1:{port}/hook/s3cr3t-path"),
        };
        let a = Alert::new(
            crate::Event::ProtectedRefused,
            "Protected disc",
            "Set aside",
        )
        .disc("cd-1234")
        .drive("/dev/sr1");
        let s = Secrets::default();
        assert!(send(&a, &c, &s, &[]).unwrap().contains("HTTP 204"));
        let e = send(&a, &c, &s, &[]).unwrap_err();
        assert!(e.contains("HTTP 500") && !e.contains("s3cr3t"), "{e}");
        let reqs = h.join().unwrap();
        let (head, body) = reqs[0].split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /hook/s3cr3t-path HTTP/1.1"));
        assert!(!head.contains("Authorization"));
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["event"], "protected-refused");
        assert_eq!(v["disc"], "cd-1234");
        assert_eq!(v["drive"], "/dev/sr1");
        assert_eq!(v["tool"], "drivesalvage");
    }
}
