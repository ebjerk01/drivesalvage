// SPDX-License-Identifier: GPL-3.0-or-later
//! E-mail alerts: a small SMTP submission client.
//!
//! STARTTLS (port 587) or TLS from the start (port 465); a login is only
//! sent over an encrypted connection. A server that does not offer STARTTLS
//! when it was asked for is refused (no silent fallback to plain text), and
//! anything a server sends ahead of the TLS handshake is refused too.
//!
//! Provenance: original code after RFC 5321 (EHLO, MAIL, RCPT, DATA,
//! QUIT, reply codes, dot-stuffing 4.5.2), RFC 3207 (STARTTLS, discarding
//! pre-TLS state), RFC 4954 (AUTH) with RFC 4616 (PLAIN) and the LOGIN
//! mechanism (draft-murchison-sasl-login), RFC 5322 (message format), RFC
//! 2045 (base64 transfer encoding) and RFC 2047 (encoded words).

use std::io::{Read, Write};
use std::time::Duration;

use drivesalvage_net::base64;
use drivesalvage_net::tls::{self, Stream};

use crate::config::{Email, Secrets, Security};
use crate::event::Alert;
use crate::Result;

/// Checks an e-mail address enough to keep it out of SMTP command syntax.
pub fn check_address(a: &str) -> Result<()> {
    let ok = (3..=254).contains(&a.len())
        && a.matches('@').count() == 1
        && !a.starts_with('@')
        && !a.ends_with('@')
        && a.chars()
            .all(|c| c.is_ascii_graphic() && !"<>()[],;:\\\"".contains(c));
    if ok {
        Ok(())
    } else {
        Err(format!("'{a}' is not a valid e-mail address"))
    }
}

struct Conn {
    s: Stream,
    buf: Vec<u8>,
    host: String,
}

impl Conn {
    fn line(&mut self) -> Result<String> {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let l: Vec<u8> = self.buf.drain(..=i).collect();
                return Ok(String::from_utf8_lossy(&l).trim_end().to_owned());
            }
            if self.buf.len() > 4096 {
                return Err(format!("{}: reply line too long", self.host));
            }
            let mut b = [0u8; 1024];
            let n = self
                .s
                .read(&mut b)
                .map_err(|e| format!("{}: connection failed: {e}", self.host))?;
            if n == 0 {
                return Err(format!("{}: the server closed the connection", self.host));
            }
            self.buf.extend_from_slice(&b[..n]);
        }
    }

    /// A reply: its code and text lines.
    fn reply(&mut self) -> Result<(u16, Vec<String>)> {
        let mut lines = Vec::new();
        for _ in 0..200 {
            let l = self.line()?;
            let code = l
                .get(..3)
                .and_then(|c| c.parse::<u16>().ok())
                .ok_or_else(|| format!("{}: not an SMTP reply", self.host))?;
            let last = l.as_bytes().get(3) != Some(&b'-');
            lines.push(l.get(4..).unwrap_or("").to_owned());
            if last {
                return Ok((code, lines));
            }
        }
        Err(format!("{}: reply too long", self.host))
    }

    fn expect(&mut self, what: &str, want: &[u16]) -> Result<Vec<String>> {
        let (code, lines) = self.reply()?;
        if want.contains(&code) {
            Ok(lines)
        } else {
            Err(format!(
                "{}: {what} refused: {code} {}",
                self.host,
                lines.join(" ").chars().take(300).collect::<String>()
            ))
        }
    }

    fn send_raw(&mut self, data: &[u8]) -> Result<()> {
        self.s
            .write_all(data)
            .and_then(|_| self.s.flush())
            .map_err(|e| format!("{}: connection failed: {e}", self.host))
    }

    /// Sends a command; `what` names it in errors (the command itself is
    /// not repeated there, so a password never shows).
    fn cmd(&mut self, line: &str, what: &str, want: &[u16]) -> Result<Vec<String>> {
        self.send_raw(format!("{line}\r\n").as_bytes())?;
        self.expect(what, want)
    }

    fn starttls(self, roots: &[Vec<u8>]) -> Result<Conn> {
        if !self.buf.is_empty() {
            return Err(format!(
                "{}: the server sent data before the secure connection started; refused",
                self.host
            ));
        }
        let Stream::Plain(tcp) = self.s else {
            return Err(format!("{}: already secure", self.host));
        };
        Ok(Conn {
            s: tls::tls_connect(&self.host, tcp, roots)?,
            buf: Vec::new(),
            host: self.host,
        })
    }
}

/// Whether the EHLO reply lists an extension (and its parameters).
fn ext<'a>(caps: &'a [String], name: &str) -> Option<&'a str> {
    caps.iter().skip(1).find_map(|l| {
        let u = l.to_ascii_uppercase();
        let (k, rest) = u.split_once([' ', '=']).unwrap_or((&u, ""));
        (k == name).then(|| &l[l.len() - rest.len()..])
    })
}

/// An RFC 2047 header value: plain if it is short ASCII, else encoded words.
fn header_text(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    if s.is_ascii() && s.len() <= 200 {
        return s;
    }
    let mut words = Vec::new();
    let mut cur = String::new();
    for c in s.chars().take(500) {
        if cur.len() + c.len_utf8() > 45 {
            words.push(format!("=?UTF-8?B?{}?=", base64::encode(cur.as_bytes())));
            cur.clear();
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", base64::encode(cur.as_bytes())));
    }
    words.join("\r\n ")
}

/// The plain-text body of an alert e-mail.
pub fn text(alert: &Alert) -> String {
    let mut t = format!("{}\n\n{}\n\n", alert.title, alert.message);
    t.push_str(&format!("Event:   {}\n", alert.event.describe()));
    for (k, v) in [
        ("Disc:    ", &alert.disc),
        ("Library: ", &alert.library),
        ("Drive:   ", &alert.drive),
    ] {
        if let Some(v) = v {
            t.push_str(&format!("{k}{v}\n"));
        }
    }
    t.push_str(&format!("Time:    {}\n", alert.time));
    t.push_str(
        "\n-- \nSent by drivesalvage. Change alerts in the app's Preferences or with \
         `drivesalvage alert config`.\n",
    );
    t
}

/// The whole message (RFC 5322, base64 body), CRLF line ends.
pub fn message(alert: &Alert, from: &str, to: &[String], now: i64) -> String {
    let mut m = String::new();
    m.push_str(&format!("From: drivesalvage <{from}>\r\n"));
    m.push_str(&format!("To: {}\r\n", to.join(", ")));
    m.push_str(&format!("Subject: {}\r\n", header_text(&alert.title)));
    m.push_str(&format!("Date: {}\r\n", crate::clock::rfc5322(now)));
    m.push_str(&format!(
        "Message-ID: <{now}.{}.{}@drivesalvage.invalid>\r\n",
        std::process::id(),
        alert.event.name()
    ));
    m.push_str("MIME-Version: 1.0\r\n");
    m.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    m.push_str("Content-Transfer-Encoding: base64\r\n");
    m.push_str(&format!(
        "X-Drivesalvage-Event: {}\r\n\r\n",
        alert.event.name()
    ));
    let body = base64::encode(text(alert).replace('\n', "\r\n").as_bytes());
    for chunk in body.as_bytes().chunks(76) {
        m.push_str(&String::from_utf8_lossy(chunk));
        m.push_str("\r\n");
    }
    m
}

/// Sends `alert` by e-mail with the configured server.
pub fn send(alert: &Alert, c: &Email, s: &Secrets, roots: &[Vec<u8>]) -> Result<String> {
    if c.server.is_empty() || c.from.is_empty() || c.to.is_empty() {
        return Err("e-mail: set email.server, email.from and email.to first".into());
    }
    for a in std::iter::once(&c.from).chain(&c.to) {
        check_address(a)?;
    }
    if !c.username.is_empty() && c.security == Security::None {
        return Err("e-mail: a login needs security starttls or tls".into());
    }
    let host = c.server.trim().to_ascii_lowercase();
    let tcp = tls::connect(&host, c.port, Duration::from_secs(30))?;
    let s0 = match c.security {
        Security::Tls => tls::tls_connect(&host, tcp, roots)?,
        _ => Stream::Plain(tcp),
    };
    let mut conn = Conn {
        s: s0,
        buf: Vec::new(),
        host: host.clone(),
    };
    conn.expect("the greeting", &[220])?;
    let mut caps = conn.cmd("EHLO localhost", "EHLO", &[250])?;
    if c.security == Security::Starttls {
        if ext(&caps, "STARTTLS").is_none() {
            return Err(format!(
                "{host}: the server does not offer STARTTLS; not sending anything unencrypted \
                 (use security tls on port 465, if the server has it)"
            ));
        }
        conn.cmd("STARTTLS", "STARTTLS", &[220])?;
        conn = conn.starttls(roots)?;
        caps = conn.cmd("EHLO localhost", "EHLO", &[250])?;
    }
    if !c.username.is_empty() {
        if !conn.s.is_tls() {
            return Err(format!("{host}: not encrypted; the login is not sent"));
        }
        let pw = s
            .smtp_password
            .as_deref()
            .ok_or("e-mail: set the password first (alert config secret smtp-password)")?;
        let mechs = ext(&caps, "AUTH").unwrap_or("").to_ascii_uppercase();
        let mechs: Vec<&str> = mechs.split_whitespace().collect();
        let bad = |e: String| {
            if e.contains(" 535 ") || e.contains(" 534 ") || e.contains(": login refused: 5") {
                format!("{host}: the login was refused: check email.username and smtp-password")
            } else {
                e
            }
        };
        if mechs.contains(&"PLAIN") {
            let token = base64::encode(format!("\0{}\0{pw}", c.username).as_bytes());
            conn.cmd(&format!("AUTH PLAIN {token}"), "login", &[235])
                .map_err(bad)?;
        } else if mechs.contains(&"LOGIN") {
            conn.cmd("AUTH LOGIN", "login", &[334]).map_err(bad)?;
            conn.cmd(&base64::encode(c.username.as_bytes()), "login", &[334])
                .map_err(bad)?;
            conn.cmd(&base64::encode(pw.as_bytes()), "login", &[235])
                .map_err(bad)?;
        } else {
            return Err(format!(
                "{host}: the server offers no login method drivesalvage supports (PLAIN, LOGIN)"
            ));
        }
    }
    conn.cmd(&format!("MAIL FROM:<{}>", c.from), "the sender", &[250])?;
    for to in &c.to {
        conn.cmd(&format!("RCPT TO:<{to}>"), "a recipient", &[250, 251])?;
    }
    conn.cmd("DATA", "DATA", &[354])?;
    let mut data = String::new();
    for l in message(alert, &c.from, &c.to, crate::clock::now_secs()).split_inclusive("\r\n") {
        if l.starts_with('.') {
            data.push('.');
        }
        data.push_str(l);
    }
    data.push_str(".\r\n");
    conn.send_raw(data.as_bytes())?;
    conn.expect("the message", &[250])?;
    let _ = conn.cmd("QUIT", "QUIT", &[221]);
    Ok(format!(
        "sent to {} recipient{} through {host}{}",
        c.to.len(),
        if c.to.len() == 1 { "" } else { "s" },
        if conn.s.is_tls() { " (encrypted)" } else { "" }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::TestCa;
    use std::net::TcpListener;

    trait Rw: Read + Write {}
    impl<T: Read + Write> Rw for T {}

    fn line(s: &mut dyn Rw) -> Option<String> {
        let mut l = Vec::new();
        let mut b = [0u8; 1];
        loop {
            match s.read(&mut b) {
                Ok(1) => {
                    l.push(b[0]);
                    if b[0] == b'\n' {
                        return Some(String::from_utf8_lossy(&l).trim_end().to_owned());
                    }
                }
                _ => return None,
            }
        }
    }

    #[derive(Default, Debug)]
    struct Seen {
        commands: Vec<String>,
        data: String,
        tls_used: bool,
    }

    /// One SMTP session; returns true when the client asked for STARTTLS.
    fn session(s: &mut dyn Rw, seen: &mut Seen, secure: bool, starttls: bool, greet: bool) -> bool {
        if greet {
            s.write_all(b"220 test.invalid ESMTP\r\n").unwrap();
        }
        while let Some(l) = line(s) {
            seen.commands.push(l.clone());
            let u = l.to_ascii_uppercase();
            let r: &[u8] = if u.starts_with("EHLO") {
                if starttls && !secure {
                    b"250-test.invalid\r\n250-8BITMIME\r\n250 STARTTLS\r\n"
                } else {
                    b"250-test.invalid\r\n250-AUTH LOGIN PLAIN\r\n250 SIZE 1000000\r\n"
                }
            } else if u == "STARTTLS" {
                s.write_all(b"220 go ahead\r\n").unwrap();
                return true;
            } else if u.starts_with("AUTH PLAIN ") {
                let ok = l[11..] == base64::encode(b"\0me\0hunter2");
                if ok {
                    b"235 ok\r\n"
                } else {
                    b"535 5.7.8 bad credentials\r\n"
                }
            } else if u.starts_with("MAIL FROM") || u.starts_with("RCPT TO") {
                b"250 ok\r\n"
            } else if u == "DATA" {
                s.write_all(b"354 go\r\n").unwrap();
                while let Some(d) = line(s) {
                    if d == "." {
                        break;
                    }
                    seen.data.push_str(&d);
                    seen.data.push('\n');
                }
                b"250 queued\r\n"
            } else if u == "QUIT" {
                s.write_all(b"221 bye\r\n").unwrap();
                return false;
            } else {
                b"502 no\r\n"
            };
            s.write_all(r).unwrap();
        }
        false
    }

    fn server(implicit: bool, starttls: bool) -> (u16, std::thread::JoinHandle<Seen>, Vec<u8>) {
        let ca = TestCa::new();
        let root = ca.root_der.clone();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let mut seen = Seen::default();
            let (c, _) = l.accept().unwrap();
            if implicit {
                let mut t = ca.accept(c);
                seen.tls_used = true;
                session(&mut t, &mut seen, true, starttls, true);
            } else {
                let mut c = c;
                if session(&mut c, &mut seen, false, starttls, true) {
                    let mut t = ca.accept(c);
                    seen.tls_used = true;
                    session(&mut t, &mut seen, true, starttls, false);
                }
            }
            seen
        });
        (port, h, root)
    }

    fn email(port: u16, security: Security) -> Email {
        Email {
            enabled: true,
            server: "localhost".into(),
            port,
            security,
            username: "me".into(),
            from: "discs@example.org".into(),
            to: vec!["you@example.org".into(), "backup@example.org".into()],
        }
    }

    fn secrets() -> Secrets {
        Secrets {
            smtp_password: Some("hunter2".into()),
            ..Default::default()
        }
    }

    #[test]
    fn starttls_login_and_message() {
        let (port, h, root) = server(false, true);
        let a = Alert::new(
            crate::Event::DiscAttention,
            "Disc 7 is failing – réplacé",
            "line\n.dot",
        );
        let r = send(&a, &email(port, Security::Starttls), &secrets(), &[root]).unwrap();
        assert_eq!(r, "sent to 2 recipients through localhost (encrypted)");
        let seen = h.join().unwrap();
        assert!(seen.tls_used);
        let c = &seen.commands;
        assert_eq!(c[0], "EHLO localhost");
        assert_eq!(c[1], "STARTTLS");
        assert_eq!(c[2], "EHLO localhost");
        assert!(c[3].starts_with("AUTH PLAIN "));
        assert_eq!(c[4], "MAIL FROM:<discs@example.org>");
        assert_eq!(c[5], "RCPT TO:<you@example.org>");
        assert_eq!(c[6], "RCPT TO:<backup@example.org>");
        assert!(seen.data.contains("Subject: =?UTF-8?B?"));
        assert!(seen.data.contains("Content-Transfer-Encoding: base64"));
        let body: String = seen.data.split("\n\n").nth(1).unwrap().lines().collect();
        assert!(!body.is_empty());
    }

    #[test]
    fn implicit_tls_and_refusals() {
        let (port, h, root) = server(true, false);
        let a = Alert::test();
        let r = send(&a, &email(port, Security::Tls), &secrets(), &[root]).unwrap();
        assert!(r.ends_with("(encrypted)"));
        assert!(h.join().unwrap().commands[1].starts_with("AUTH PLAIN"));

        // A wrong password: refused, and the password is not in the error.
        let (port, h, root) = server(true, false);
        let wrong = Secrets {
            smtp_password: Some("letmein".into()),
            ..Default::default()
        };
        let e = send(&a, &email(port, Security::Tls), &wrong, &[root]).unwrap_err();
        assert!(
            e.contains("login was refused") && !e.contains("letmein"),
            "{e}"
        );
        drop(h);

        // No STARTTLS offered: nothing is sent unencrypted.
        let (port, h, root) = server(false, false);
        let e = send(&a, &email(port, Security::Starttls), &secrets(), &[root]).unwrap_err();
        assert!(e.contains("does not offer STARTTLS"), "{e}");
        drop(h);

        // Plain without a login (a local relay).
        let (port, h, _) = server(false, false);
        let mut c = email(port, Security::None);
        c.username.clear();
        assert!(!send(&a, &c, &Secrets::default(), &[])
            .unwrap()
            .contains("encrypted"));
        let seen = h.join().unwrap();
        assert!(!seen.commands.iter().any(|l| l.starts_with("AUTH")));
        assert!(seen.data.contains("X-Drivesalvage-Event: test"));
        c.username = "me".into();
        assert!(send(&a, &c, &secrets(), &[]).is_err());
    }

    #[test]
    fn addresses_and_headers() {
        assert!(check_address("a@b.org").is_ok());
        for bad in [
            "",
            "a",
            "@b",
            "a@",
            "a b@c",
            "a@b@c",
            "<a@b>",
            "a@b\r\nRCPT TO:<x@y>",
        ] {
            assert!(check_address(bad).is_err(), "{bad}");
        }
        assert_eq!(header_text("Plain title"), "Plain title");
        assert_eq!(header_text("a\r\nBcc: x"), "aBcc: x");
        let h = header_text(&"æ".repeat(40));
        assert!(h.lines().all(|l| l.trim().len() <= 75), "{h}");
    }
}
