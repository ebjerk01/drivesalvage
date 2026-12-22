// SPDX-License-Identifier: GPL-3.0-or-later
//! The one network client of drivesalvage: HTTP/1.1 over plain TCP or TLS,
//! and TLS streams for other protocols (SMTP). Every online feature that uses
//! it (the AccurateRip lookup, MusicBrainz names, ntfy, webhook and e-mail
//! alerts) is opt-in and off by default; nothing here runs on its own.
//!
//! - No proxies, no cookies, no compression (`Accept-Encoding` is not sent).
//! - Bounded: a time limit per connection, at most [`Options::max_body`]
//!   bytes of body and 64 KiB of header, at most five redirects (GET only,
//!   never from `https` to `http`).
//! - Errors name the host, never the path or query of a URL (a webhook URL
//!   can hold a token) and never a header value.
//!
//! Provenance: original code. HTTP/1.1 message syntax, `Content-Length`,
//! chunked transfer coding and redirects from RFC 9112 (sections 2-7) and
//! RFC 9110 (15.4 redirection, 9.3 methods); URL syntax from RFC 3986. TLS
//! through the rustls crate with the system's CA certificates
//! (rustls-native-certs).

pub mod base64;
pub mod http;
pub mod tls;
pub mod url;

pub use http::{get, post, request, Options, Response};
pub use tls::{tls_connect, Stream};
pub use url::Url;

/// Errors are plain, actionable messages.
pub type Result<T> = std::result::Result<T, String>;
