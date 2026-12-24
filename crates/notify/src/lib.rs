// SPDX-License-Identifier: GPL-3.0-or-later
//! Alerts: tell the user when something in an unattended run needs them.
//!
//! An [`Alert`] (one of the [`Event`]s, a title and a message) goes to every
//! sink that is switched on in the [`Config`]:
//!
//! - **desktop**: a freedesktop notification over the session D-Bus; on by
//!   default when a desktop session exists;
//! - **ntfy** (any server), a **webhook** (JSON POST) and **e-mail** (SMTP
//!   with STARTTLS or TLS): opt-in, off by default, each with its own switch.
//!
//! The configuration is `alerts.json` in the drivesalvage configuration
//! folder; passwords and tokens are kept apart in `alerts-secrets.json`,
//! readable by the owner only (0600), and never logged or shown.
//!
//! Provenance: original code. Desktop notifications after the freedesktop
//! Desktop Notifications Specification 1.2 (`org.freedesktop.Notifications`
//! `Notify`, hints `urgency` and `desktop-entry`); ntfy after its public
//! publishing documentation (docs.ntfy.sh/publish, "Publish as JSON");
//! SMTP after RFC 5321, RFC 3207 (STARTTLS), RFC 4954 and RFC 4616 (AUTH
//! PLAIN), RFC 5322 and RFC 2045/2047 (message format); free space through
//! statvfs(3).

pub mod clock;
pub mod config;
pub mod desktop;
pub mod event;
pub mod ntfy;
pub mod smtp;
pub mod storage;
pub mod webhook;

use serde::Serialize;

pub use config::{Config, Secrets};

pub use event::{Alert, Event, Sink};

/// Errors are plain, actionable messages.
pub type Result<T> = std::result::Result<T, String>;

/// What one sink did with an alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub sink: Sink,
    pub ok: bool,
    /// What happened, in plain words (never a secret).
    pub detail: String,
}

/// Where alerts go: the settings plus test hooks.
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub config: Config,
    pub secrets: Secrets,
    /// Extra trusted CA certificates (DER), for local test servers.
    pub extra_roots: Vec<Vec<u8>>,
    /// A D-Bus address to use instead of the session bus (tests).
    pub dbus_address: Option<String>,
}

impl Target {
    /// The settings from the configuration folder.
    pub fn load(dir: &std::path::Path) -> Result<Target> {
        Ok(Target {
            config: Config::load(&dir.join(config::CONFIG_FILE))?,
            secrets: Secrets::load(&dir.join(config::SECRETS_FILE))?,
            ..Target::default()
        })
    }

    /// Sends `alert` to every sink that is on and wants this event. Sinks
    /// that are off are not listed.
    pub fn send(&self, alert: &Alert) -> Vec<Outcome> {
        if !self.config.wants(alert.event) {
            return Vec::new();
        }
        Sink::ALL
            .into_iter()
            .filter(|s| self.config.sink_on(*s))
            .map(|s| self.send_to(s, alert))
            .collect()
    }

    /// Sends `alert` to one sink, on or not (for a test of its settings).
    pub fn send_to(&self, sink: Sink, alert: &Alert) -> Outcome {
        let r = match sink {
            Sink::Desktop => desktop::send(alert, self.dbus_address.as_deref()),
            Sink::Ntfy => ntfy::send(alert, &self.config.ntfy, &self.secrets, &self.extra_roots),
            Sink::Webhook => webhook::send(
                alert,
                &self.config.webhook,
                &self.secrets,
                &self.extra_roots,
            ),
            Sink::Email => smtp::send(alert, &self.config.email, &self.secrets, &self.extra_roots),
        };
        match r {
            Ok(detail) => Outcome {
                sink,
                ok: true,
                detail,
            },
            Err(detail) => Outcome {
                sink,
                ok: false,
                detail,
            },
        }
    }
}

/// Sends an alert with the user's settings (`dir`: the configuration
/// folder, see [`config::dir`]). Problems with the settings files are
/// returned as one failed outcome; nothing panics or blocks for long (each
/// network sink has a time limit).
pub fn send(dir: &std::path::Path, alert: &Alert) -> Vec<Outcome> {
    match Target::load(dir) {
        Ok(t) => t.send(alert),
        Err(e) => vec![Outcome {
            sink: Sink::Desktop,
            ok: false,
            detail: format!("alert settings: {e}"),
        }],
    }
}

/// A local HTTP server for the sink tests.
#[cfg(test)]
pub(crate) mod testserver {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    /// Serves each canned response to one connection; returns the requests.
    pub fn http(responses: Vec<&'static str>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for resp in responses {
                let (mut c, _) = l.accept().unwrap();
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut text = String::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                    text.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut b = vec![0u8; len];
                r.read_exact(&mut b).unwrap();
                text.push_str(&String::from_utf8_lossy(&b));
                seen.push(text);
                c.write_all(resp.as_bytes()).unwrap();
            }
            seen
        });
        (port, h)
    }

    /// A test CA and a TLS server identity for localhost/127.0.0.1.
    pub struct TestCa {
        /// The CA certificate (DER), to pass as an extra root.
        pub root_der: Vec<u8>,
        server: std::sync::Arc<rustls::ServerConfig>,
    }

    impl TestCa {
        // The ring provider, as in the net crate.
        #[allow(deprecated)]
        pub fn new() -> TestCa {
            use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
            use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
            let ca_key = KeyPair::generate().expect("key");
            let mut ca = CertificateParams::new(Vec::<String>::new()).expect("params");
            ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca_cert = ca.self_signed(&ca_key).expect("ca");
            let leaf_key = KeyPair::generate().expect("key");
            let leaf = CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("params")
                .signed_by(&leaf_key, &ca_cert, &ca_key)
                .expect("leaf");
            let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
            let server = rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
                )
                .expect("server config");
            TestCa {
                root_der: ca_cert.der().to_vec(),
                server: std::sync::Arc::new(server),
            }
        }

        /// Serves TLS on an accepted socket (the handshake happens on first
        /// use).
        pub fn accept(
            &self,
            tcp: std::net::TcpStream,
        ) -> rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream> {
            rustls::StreamOwned::new(
                rustls::ServerConnection::new(self.server.clone()).expect("server conn"),
                tcp,
            )
        }
    }
}
