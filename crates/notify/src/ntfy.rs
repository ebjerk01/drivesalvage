// SPDX-License-Identifier: GPL-3.0-or-later
//! ntfy push messages (any ntfy server).
//!
//! Provenance: original code after the public ntfy documentation
//! (docs.ntfy.sh/publish: "Publish as JSON" with `topic`, `title`,
//! `message`, `priority` and `tags`; access tokens as `Authorization:
//! Bearer`).

use crate::config::{valid_topic, Ntfy, Secrets};
use crate::event::Alert;
use crate::Result;

/// The JSON message for ntfy.
pub fn body(alert: &Alert, topic: &str) -> serde_json::Value {
    serde_json::json!({
        "topic": topic,
        "title": alert.title,
        "message": alert.message,
        "priority": alert.event.ntfy_priority(),
        "tags": ["drivesalvage", alert.event.name()],
    })
}

/// Publishes `alert` to the configured topic.
pub fn send(alert: &Alert, c: &Ntfy, s: &Secrets, extra_roots: &[Vec<u8>]) -> Result<String> {
    if !valid_topic(&c.topic) {
        return Err("ntfy: set a topic first (ntfy.topic)".into());
    }
    let server = c.server.trim_end_matches('/');
    let url = drivesalvage_net::Url::parse(server).map_err(|e| format!("ntfy server: {e}"))?;
    let auth = s.ntfy_token.as_ref().map(|t| format!("Bearer {t}"));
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
        &format!("{server}/"),
        &headers,
        body(alert, &c.topic).to_string().as_bytes(),
        &opts,
    )
    .map_err(|e| format!("ntfy: {e}"))?;
    match r.status {
        200..=299 => Ok(format!("sent to {} topic {}", url.host, c.topic)),
        401 | 403 => Err(format!(
            "ntfy: {} refused the message (HTTP {}): check the access token (ntfy-token)",
            url.host, r.status
        )),
        429 => Err(format!(
            "ntfy: {} says too many messages (HTTP 429)",
            url.host
        )),
        s => Err(format!("ntfy: {} answered HTTP {s}", url.host)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver;

    #[test]
    fn publishes_json_with_a_token() {
        let (port, h) = testserver::http(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        ]);
        let c = Ntfy {
            enabled: true,
            server: format!("http://127.0.0.1:{port}/"),
            topic: "discs".into(),
        };
        let s = Secrets {
            ntfy_token: Some("tk_secret".into()),
            ..Default::default()
        };
        let a = Alert::new(
            crate::Event::BatchCompleted,
            "Batch done",
            "12 discs, 1 damaged",
        );
        assert_eq!(
            send(&a, &c, &s, &[]).unwrap(),
            "sent to 127.0.0.1 topic discs"
        );
        let e = send(&a, &c, &s, &[]).unwrap_err();
        assert!(e.contains("ntfy-token") && !e.contains("tk_secret"), "{e}");
        let reqs = h.join().unwrap();
        let (head, body) = reqs[0].split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST / HTTP/1.1"));
        assert!(head.contains("Authorization: Bearer tk_secret"));
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["topic"], "discs");
        assert_eq!(v["title"], "Batch done");
        assert_eq!(v["priority"], 3);
        let bad = Ntfy {
            topic: "".into(),
            ..c
        };
        assert!(send(&a, &bad, &s, &[]).is_err());
    }
}
