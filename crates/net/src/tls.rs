// SPDX-License-Identifier: GPL-3.0-or-later
//! TCP connections and TLS client streams.
//!
//! Provenance: original code over the rustls crate (TLS 1.2/1.3, ring
//! provider) and rustls-native-certs (the system's CA store). Certificate
//! and host name checks are rustls's own (RFC 5280 path validation, RFC 6125
//! name matching); nothing here relaxes them.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::Result;

/// A plain or TLS connection.
pub enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    pub fn is_tls(&self) -> bool {
        matches!(self, Stream::Tls(_))
    }

    /// The TCP socket underneath.
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => s.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// Connects to `host:port` (every resolved address in turn) with time limits
/// on connecting, reading and writing.
pub fn connect(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .collect();
    let mut last = format!("{host} has no address");
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => {
                s.set_read_timeout(Some(timeout))
                    .and_then(|_| s.set_write_timeout(Some(timeout)))
                    .map_err(|e| format!("{host}: {e}"))?;
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = format!("cannot connect to {host} port {port}: {e}"),
        }
    }
    Err(last)
}

fn system_roots() -> &'static [CertificateDer<'static>] {
    static ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    ROOTS.get_or_init(|| rustls_native_certs::load_native_certs().certs)
}

/// The ring crypto provider. rustls 0.23.48 deprecated it because it has no
/// post-quantum key exchange; the alternative (aws-lc-rs) is a C library,
/// which this workspace keeps out of its dependencies.
#[allow(deprecated)]
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn config(extra_roots: &[Vec<u8>]) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    let (_, _) = roots.add_parsable_certificates(system_roots().iter().cloned());
    for der in extra_roots {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| format!("an extra CA certificate is not usable: {e}"))?;
    }
    if roots.is_empty() {
        return Err("no CA certificates found (install the ca-certificates package)".into());
    }
    let cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// Starts TLS on a connected socket (HTTPS, SMTPS, or SMTP after STARTTLS)
/// and completes the handshake, so certificate problems show here.
/// `extra_roots` are DER CA certificates trusted besides the system's.
pub fn tls_connect(host: &str, tcp: TcpStream, extra_roots: &[Vec<u8>]) -> Result<Stream> {
    let name = ServerName::try_from(host.to_owned())
        .map_err(|_| format!("{host}: not a valid TLS server name"))?;
    let conn = ClientConnection::new(config(extra_roots)?, name)
        .map_err(|e| format!("{host}: TLS setup: {e}"))?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn
            .complete_io(&mut s.sock)
            .map_err(|e| format!("{host}: secure connection failed: {e}"))?;
    }
    Ok(Stream::Tls(Box::new(s)))
}

/// A local CA and a server certificate for `localhost`/`127.0.0.1`, for
/// tests of the TLS client (`drivesalvage-notify` has its own copy).
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection};

    /// A test CA and server identity.
    pub struct TestCa {
        /// The CA certificate (DER), to pass as an extra root.
        pub root_der: Vec<u8>,
        server: Arc<ServerConfig>,
    }

    impl TestCa {
        pub fn new() -> TestCa {
            use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
            let ca_key = KeyPair::generate().expect("key");
            let mut ca = CertificateParams::new(Vec::<String>::new()).expect("params");
            ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let ca_cert = ca.self_signed(&ca_key).expect("ca");
            let leaf_key = KeyPair::generate().expect("key");
            let leaf = CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .expect("params")
                .signed_by(&leaf_key, &ca_cert, &ca_key)
                .expect("leaf");
            let server = ServerConfig::builder_with_provider(provider())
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
                server: Arc::new(server),
            }
        }

        /// Serves TLS on an accepted socket (the handshake happens on first
        /// use).
        pub fn accept(&self, tcp: TcpStream) -> StreamOwned<ServerConnection, TcpStream> {
            StreamOwned::new(
                ServerConnection::new(self.server.clone()).expect("server conn"),
                tcp,
            )
        }
    }

    impl Default for TestCa {
        fn default() -> Self {
            TestCa::new()
        }
    }
}
