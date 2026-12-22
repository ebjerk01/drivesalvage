// SPDX-License-Identifier: GPL-3.0-or-later
//! `http://` and `https://` URLs: scheme, host, port and the request target.
//!
//! Provenance: original code after RFC 3986 section 3 (scheme, authority,
//! path, query). User information (`user:pass@`) is refused: credentials go
//! in headers, where they are not logged.

use crate::Result;

/// A parsed URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub https: bool,
    pub host: String,
    pub port: u16,
    /// Path and query (`/a/b?c=d`), at least `/`.
    pub target: String,
}

impl Url {
    pub fn parse(url: &str) -> Result<Url> {
        let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = url.strip_prefix("http://") {
            (false, r)
        } else {
            return Err("only http:// and https:// URLs are supported".into());
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, mut target) = rest.split_at(end);
        if authority.contains('@') {
            return Err("a URL with a user name or password is not supported; \
                        put credentials in the settings instead"
                .into());
        }
        if let Some(i) = target.find('#') {
            target = &target[..i];
        }
        let target = if target.starts_with('?') {
            format!("/{target}")
        } else if target.is_empty() {
            "/".to_owned()
        } else {
            target.to_owned()
        };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or("bad IPv6 address in URL")?;
            let port = match after.strip_prefix(':') {
                Some(p) => p.parse().map_err(|_| "bad port in URL")?,
                None if after.is_empty() => default_port(https),
                None => return Err("bad host in URL".into()),
            };
            if h.is_empty()
                || !h
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
            {
                return Err("bad IPv6 address in URL".into());
            }
            (h.to_owned(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (
                    h.to_owned(),
                    p.parse::<u16>().map_err(|_| "bad port in URL")?,
                ),
                None => (authority.to_owned(), default_port(https)),
            }
        };
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_:".contains(c))
        {
            return Err("bad host in URL".into());
        }
        if port == 0 {
            return Err("bad port in URL".into());
        }
        if target.chars().any(|c| c.is_control() || c == ' ') {
            return Err(format!("{host}: bad characters in the URL path"));
        }
        Ok(Url {
            https,
            host: host.to_ascii_lowercase(),
            port,
            target,
        })
    }

    /// `host` or `host:port` (non-default port), for the `Host` header.
    pub fn host_header(&self) -> String {
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port(self.https) {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }

    /// The URL as text.
    pub fn as_string(&self) -> String {
        format!(
            "{}://{}{}",
            if self.https { "https" } else { "http" },
            self.host_header(),
            self.target
        )
    }

    /// A `Location` header value resolved against this URL (absolute URLs,
    /// absolute paths and `//host` references; RFC 3986 5.2 for these forms).
    pub fn join(&self, location: &str) -> Result<Url> {
        let location = location.trim();
        if location.starts_with("http://") || location.starts_with("https://") {
            Url::parse(location)
        } else if let Some(rest) = location.strip_prefix("//") {
            Url::parse(&format!(
                "{}://{rest}",
                if self.https { "https" } else { "http" }
            ))
        } else if location.starts_with('/') {
            let mut u = self.clone();
            u.target = location.split('#').next().unwrap_or("/").to_owned();
            Url::parse(&u.as_string())
        } else {
            // A relative path: replace the last path segment.
            let path = self.target.split('?').next().unwrap_or("/");
            let dir = &path[..path.rfind('/').map(|i| i + 1).unwrap_or(1)];
            let mut u = self.clone();
            u.target = format!("{dir}{location}");
            Url::parse(&u.as_string())
        }
    }
}

fn default_port(https: bool) -> u16 {
    if https {
        443
    } else {
        80
    }
}

/// Percent-encodes a query or path component (RFC 3986 2.1; unreserved
/// characters stay).
pub fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_join() {
        let u = Url::parse("https://musicbrainz.org/ws/2/discid/x?fmt=json#f").unwrap();
        assert_eq!(
            u,
            Url {
                https: true,
                host: "musicbrainz.org".into(),
                port: 443,
                target: "/ws/2/discid/x?fmt=json".into()
            }
        );
        assert_eq!(u.host_header(), "musicbrainz.org");
        let p = Url::parse("http://127.0.0.1:8080?a=b").unwrap();
        assert_eq!((p.port, p.target.as_str()), (8080, "/?a=b"));
        assert_eq!(p.host_header(), "127.0.0.1:8080");
        let v6 = Url::parse("http://[::1]:99/x").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 99));
        assert_eq!(v6.host_header(), "[::1]:99");
        assert!(Url::parse("ftp://x/").is_err());
        assert!(Url::parse("https://user:pw@x/").is_err());
        assert!(Url::parse("http://a b/").is_err());
        assert!(Url::parse("http://x:0/").is_err());
        assert!(Url::parse("http:///").is_err());
        assert_eq!(
            u.join("/release/abc").unwrap().as_string(),
            "https://musicbrainz.org/release/abc"
        );
        assert_eq!(
            u.join("//archive.org/a").unwrap().as_string(),
            "https://archive.org/a"
        );
        assert_eq!(
            u.join("y?z").unwrap().as_string(),
            "https://musicbrainz.org/ws/2/discid/y?z"
        );
        assert_eq!(encode("a b/ä"), "a%20b%2F%C3%A4");
    }

    #[test]
    fn hostile_urls_do_not_panic() {
        for s in [
            "http://",
            "https://[",
            "http://[]",
            "http://[::1",
            "http://x:",
            "http://:1",
            "http://x:99999",
            "http://\u{0}",
            "https://é/",
            "http://x/\n",
        ] {
            let _ = Url::parse(s);
        }
    }
}
