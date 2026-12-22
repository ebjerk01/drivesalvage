// SPDX-License-Identifier: GPL-3.0-or-later
//! Album and track names from MusicBrainz, and cover art from the Cover Art
//! Archive: opt-in, off by default. A lookup sends the disc ID and the TOC
//! (track offsets) and nothing else; the requests carry a generic
//! User-Agent with the project's URL, as MusicBrainz asks, and are spaced
//! at least one second apart (its rate limit).
//!
//! Provenance: original code after the public MusicBrainz API documentation
//! (musicbrainz.org/doc/MusicBrainz_API: `/ws/2/discid/<id>?toc=...`,
//! `inc=recordings+artist-credits`, `fmt=json`, `cdstubs`; rate limiting and
//! User-Agent rules) and the Cover Art Archive API documentation
//! (musicbrainz.org/doc/Cover_Art_Archive/API: `/release/<mbid>/front-500`).
//! The JSON field names are those of the documented web service; tests use
//! hand-written responses.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::discid::Toc;

pub const SERVER: &str = "https://musicbrainz.org";
pub const COVER_SERVER: &str = "https://coverartarchive.org";
/// Most releases kept from one answer.
const MAX_RELEASES: usize = 25;

/// The User-Agent MusicBrainz asks for: application, version, contact URL.
pub fn user_agent() -> String {
    format!(
        "drivesalvage/{} ( https://github.com/ebjerk01/drivesalvage )",
        env!("CARGO_PKG_VERSION")
    )
}

/// One track's names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub number: u8,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
}

/// A release (album) that matches the disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// The release MBID (empty for a CD stub).
    pub id: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub barcode: String,
    /// Which medium of the release is this disc (1-based), and how many.
    pub disc: u32,
    pub discs: u32,
    pub tracks: Vec<Track>,
    /// A CD stub (user-submitted, unreviewed), not a release.
    #[serde(default)]
    pub stub: bool,
}

impl Release {
    /// One line for a list: `Artist - Title (date, country, disc 1/2)`.
    pub fn summary(&self) -> String {
        let mut extra = Vec::new();
        for s in [&self.date, &self.country] {
            if !s.is_empty() {
                extra.push(s.clone());
            }
        }
        if self.discs > 1 {
            extra.push(format!("disc {} of {}", self.disc, self.discs));
        }
        if self.stub {
            extra.push("CD stub".into());
        }
        let x = if extra.is_empty() {
            String::new()
        } else {
            format!(" ({})", extra.join(", "))
        };
        format!("{} - {}{x}", self.artist, self.title)
    }
}

/// What a lookup found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lookup {
    pub disc_id: String,
    pub toc: String,
    pub releases: Vec<Release>,
    /// The releases came from a fuzzy TOC search (no exact disc ID match).
    pub fuzzy: bool,
}

/// Where and how to look things up.
#[derive(Debug, Clone)]
pub struct Client {
    pub server: String,
    pub cover_server: String,
    pub net: drivesalvage_net::Options,
    /// Least time between two requests.
    pub spacing: Duration,
}

impl Default for Client {
    fn default() -> Self {
        Client {
            server: SERVER.into(),
            cover_server: COVER_SERVER.into(),
            net: drivesalvage_net::Options {
                user_agent: user_agent(),
                timeout: Duration::from_secs(20),
                max_body: 4 << 20,
                ..Default::default()
            },
            spacing: Duration::from_millis(1100),
        }
    }
}

/// When the last request went out (process-wide: the rate limit is per
/// client application).
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

impl Client {
    fn get(&self, url: &str, accept_json: bool) -> Result<drivesalvage_net::Response, String> {
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = *last {
                let since = t.elapsed();
                if since < self.spacing {
                    std::thread::sleep(self.spacing - since);
                }
            }
            *last = Some(Instant::now());
        }
        let headers: &[(&str, &str)] = if accept_json {
            &[("Accept", "application/json")]
        } else {
            &[]
        };
        drivesalvage_net::request("GET", url, headers, None, &self.net)
    }

    /// Looks the disc up: by disc ID, and by TOC when the ID is unknown
    /// (fuzzy). CD stubs are included and marked.
    pub fn lookup(&self, toc: &Toc) -> Result<Lookup, String> {
        let id = toc.disc_id();
        let url = format!(
            "{}/ws/2/discid/{id}?toc={}&inc=recordings+artist-credits&fmt=json",
            self.server.trim_end_matches('/'),
            toc.param()
        );
        let r = self
            .get(&url, true)
            .map_err(|e| format!("MusicBrainz: {e}"))?;
        let (releases, fuzzy) = match r.status {
            200 => {
                let v: Value = serde_json::from_slice(&r.body)
                    .map_err(|e| format!("MusicBrainz: not a valid answer: {e}"))?;
                // An exact match answers with the disc (its `id`); a fuzzy TOC
                // search with a bare release list.
                (
                    parse(&v, &id, toc),
                    v.get("id").is_none() && v.get("releases").is_some(),
                )
            }
            404 => (Vec::new(), false),
            503 | 429 => {
                return Err("MusicBrainz is busy (rate limit); try again in a minute".into())
            }
            s => return Err(format!("MusicBrainz answered HTTP {s}")),
        };
        Ok(Lookup {
            disc_id: id,
            toc: toc.param(),
            releases,
            fuzzy,
        })
    }

    /// The front cover of a release (JPEG or PNG bytes), `None` if it has
    /// none.
    pub fn front_cover(&self, release: &str) -> Result<Option<Vec<u8>>, String> {
        if release.is_empty() || !release.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err("cover art: not a release ID".into());
        }
        let url = format!(
            "{}/release/{release}/front-500",
            self.cover_server.trim_end_matches('/')
        );
        let r = self
            .get(&url, false)
            .map_err(|e| format!("Cover Art Archive: {e}"))?;
        match r.status {
            200 => {
                let b = r.body;
                let image =
                    b.starts_with(&[0xff, 0xd8, 0xff]) || b.starts_with(b"\x89PNG\r\n\x1a\n");
                if image {
                    Ok(Some(b))
                } else {
                    Err("Cover Art Archive: the answer is not a JPEG or PNG image".into())
                }
            }
            404 => Ok(None),
            s => Err(format!("Cover Art Archive answered HTTP {s}")),
        }
    }
}

fn credit(v: &Value) -> String {
    let mut s = String::new();
    for c in v.as_array().into_iter().flatten() {
        s.push_str(
            c["name"]
                .as_str()
                .or_else(|| c["artist"]["name"].as_str())
                .unwrap_or(""),
        );
        s.push_str(c["joinphrase"].as_str().unwrap_or(""));
    }
    s
}

fn text(v: &Value, max: usize) -> String {
    v.as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect()
}

/// The releases in a discid answer, for the medium holding this disc.
pub fn parse(v: &Value, disc_id: &str, toc: &Toc) -> Vec<Release> {
    let mut out = Vec::new();
    if let Some(rels) = v["releases"].as_array() {
        for r in rels.iter().take(MAX_RELEASES) {
            let media = r["media"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            let count = toc.offsets.len();
            // The medium with this disc ID, else (fuzzy) one with as many tracks.
            let pick = media
                .iter()
                .position(|m| {
                    m["discs"]
                        .as_array()
                        .is_some_and(|d| d.iter().any(|d| d["id"] == disc_id))
                })
                .or_else(|| {
                    media.iter().position(|m| {
                        m["tracks"].as_array().map(Vec::len) == Some(count)
                            || m["track-count"].as_u64() == Some(count as u64)
                    })
                });
            let Some(i) = pick else { continue };
            let m = &media[i];
            let album_artist = credit(&r["artist-credit"]);
            let tracks = m["tracks"]
                .as_array()
                .into_iter()
                .flatten()
                .take(99)
                .enumerate()
                .map(|(k, t)| {
                    let artist = credit(&t["artist-credit"]);
                    Track {
                        number: t["position"]
                            .as_u64()
                            .filter(|p| (1..=99).contains(p))
                            .unwrap_or(k as u64 + 1) as u8,
                        title: text(
                            if t["title"].is_string() {
                                &t["title"]
                            } else {
                                &t["recording"]["title"]
                            },
                            500,
                        ),
                        artist: if artist.is_empty() {
                            album_artist.clone()
                        } else {
                            artist
                        },
                        length_ms: t["length"].as_u64(),
                        recording: t["recording"]["id"].as_str().map(str::to_owned),
                    }
                })
                .collect();
            out.push(Release {
                id: text(&r["id"], 64),
                title: text(&r["title"], 500),
                artist: album_artist,
                date: text(&r["date"], 32),
                country: text(&r["country"], 8),
                barcode: text(&r["barcode"], 32),
                disc: m["position"].as_u64().unwrap_or(i as u64 + 1) as u32,
                discs: media.len().max(1) as u32,
                tracks,
                stub: false,
            });
        }
    } else if v["tracks"].is_array() && v["title"].is_string() {
        // A CD stub: title, artist and track titles only.
        let artist = text(&v["artist"], 500);
        out.push(Release {
            id: String::new(),
            title: text(&v["title"], 500),
            artist: artist.clone(),
            date: String::new(),
            country: String::new(),
            barcode: text(&v["barcode"], 32),
            disc: 1,
            discs: 1,
            tracks: v["tracks"]
                .as_array()
                .into_iter()
                .flatten()
                .take(99)
                .enumerate()
                .map(|(k, t)| Track {
                    number: k as u8 + 1,
                    title: text(&t["title"], 500),
                    artist: {
                        let a = text(&t["artist"], 500);
                        if a.is_empty() {
                            artist.clone()
                        } else {
                            a
                        }
                    },
                    length_ms: t["length"].as_u64(),
                    recording: None,
                })
                .collect(),
            stub: true,
        });
    }
    out
}

/// What is kept for a disc (`musicbrainz.json` in a library disc folder,
/// `NAME.names.json` next to a rip).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Names {
    pub format: u32,
    /// `named`, `needs-a-name` (several matches, none chosen) or `not-found`.
    pub status: String,
    pub disc_id: String,
    pub toc: String,
    /// The chosen release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
    /// The matches to choose from (`needs-a-name`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Release>,
    /// The cover image file, next to this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    /// When it was looked up (RFC 3339).
    pub time: String,
}

impl Names {
    /// From a lookup and a choice: `choice` is a 1-based number in the list
    /// or a release MBID. Without a choice a single match is taken and
    /// several are left as `needs-a-name`.
    pub fn from_lookup(l: &Lookup, choice: Option<&str>, time: String) -> Result<Names, String> {
        let chosen = match choice {
            Some(c) => Some(pick(&l.releases, c)?),
            None if l.releases.len() == 1 => Some(l.releases[0].clone()),
            None => None,
        };
        let status = match (&chosen, l.releases.len()) {
            (Some(_), _) => "named",
            (None, 0) => "not-found",
            (None, _) => "needs-a-name",
        };
        Ok(Names {
            format: 1,
            status: status.into(),
            disc_id: l.disc_id.clone(),
            toc: l.toc.clone(),
            candidates: if chosen.is_none() {
                l.releases.clone()
            } else {
                Vec::new()
            },
            release: chosen,
            cover: None,
            time,
        })
    }
}

/// A release by its number in the list (1-based) or its MBID.
pub fn pick(releases: &[Release], choice: &str) -> Result<Release, String> {
    if let Ok(n) = choice.parse::<usize>() {
        return releases.get(n.wrapping_sub(1)).cloned().ok_or_else(|| {
            format!(
                "there are {} matches; choose 1 to {}",
                releases.len(),
                releases.len()
            )
        });
    }
    releases
        .iter()
        .find(|r| r.id == choice)
        .cloned()
        .ok_or_else(|| format!("no match has the release ID {choice}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn toc() -> Toc {
        Toc::parse("1 3 30150 150 10150 20150").unwrap()
    }

    /// A hand-written answer in the documented shape.
    fn answer(id: &str) -> Value {
        json!({
            "id": id, "sectors": 30150, "offset-count": 3,
            "releases": [
                {"id": "11111111-2222-3333-4444-555555555555", "title": "Test Album",
                 "date": "1999-05-01", "country": "NO",
                 "artist-credit": [{"name": "Band A", "joinphrase": " & "}, {"name": "Band B"}],
                 "media": [
                    {"position": 1, "track-count": 2, "discs": [{"id": "other"}],
                     "tracks": [{"position": 1, "title": "x"}, {"position": 2, "title": "y"}]},
                    {"position": 2, "track-count": 3, "discs": [{"id": id}],
                     "tracks": [
                        {"position": 1, "title": "One", "length": 133000, "recording": {"id": "r1", "title": "One"}},
                        {"position": 2, "title": "Two\u{7}", "artist-credit": [{"name": "Guest"}]},
                        {"position": 3, "recording": {"title": "Three (rec)"}}
                     ]}
                 ]},
                {"id": "99999999-2222-3333-4444-555555555555", "title": "Test Album (reissue)",
                 "artist-credit": [{"artist": {"name": "Band A"}}],
                 "media": [{"position": 1, "discs": [{"id": id}], "tracks": [
                    {"title": "One"}, {"title": "Two"}, {"title": "Three"}]}]}
            ]
        })
    }

    #[test]
    fn parses_releases_and_stubs() {
        let t = toc();
        let id = t.disc_id();
        let r = parse(&answer(&id), &id, &t);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].artist, "Band A & Band B");
        assert_eq!((r[0].disc, r[0].discs), (2, 2));
        assert_eq!(r[0].tracks[0].length_ms, Some(133000));
        assert_eq!(r[0].tracks[1].title, "Two");
        assert_eq!(r[0].tracks[1].artist, "Guest");
        assert_eq!(r[0].tracks[2].title, "Three (rec)");
        assert_eq!(
            r[0].summary(),
            "Band A & Band B - Test Album (1999-05-01, NO, disc 2 of 2)"
        );
        assert_eq!(r[1].artist, "Band A");
        let stub = json!({"id": "x", "title": "Home mix", "artist": "Me",
            "tracks": [{"title": "A"}, {"title": "B", "artist": "You"}]});
        let s = parse(&stub, &id, &t);
        assert!(s[0].stub && s[0].tracks[1].artist == "You" && s[0].tracks[0].artist == "Me");
        // Choosing.
        let l = Lookup {
            disc_id: id.clone(),
            toc: t.param(),
            releases: r.clone(),
            fuzzy: false,
        };
        let n = Names::from_lookup(&l, None, "t".into()).unwrap();
        assert_eq!((n.status.as_str(), n.candidates.len()), ("needs-a-name", 2));
        let n = Names::from_lookup(&l, Some("2"), "t".into()).unwrap();
        assert_eq!(n.release.unwrap().title, "Test Album (reissue)");
        let n = Names::from_lookup(&l, Some("11111111-2222-3333-4444-555555555555"), "t".into())
            .unwrap();
        assert_eq!(n.status, "named");
        assert!(Names::from_lookup(&l, Some("3"), "t".into()).is_err());
        assert!(Names::from_lookup(&l, Some("0"), "t".into()).is_err());
        let none = Lookup {
            releases: vec![],
            ..l
        };
        assert_eq!(
            Names::from_lookup(&none, None, "t".into()).unwrap().status,
            "not-found"
        );
    }

    #[test]
    fn hostile_answers_do_not_panic() {
        let t = toc();
        let base = answer(&t.disc_id()).to_string().into_bytes();
        let mut seed = 99u32;
        for i in 0..3000 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mut b = base.clone();
            let p = seed as usize % b.len();
            if i % 2 == 0 {
                b[p] = (seed >> 24) as u8;
            } else {
                b.truncate(p);
            }
            if let Ok(v) = serde_json::from_slice::<Value>(&b) {
                let _ = parse(&v, "x", &t);
            }
        }
        let _ = parse(&json!({"releases": [{"media": "no"}, 5, null]}), "x", &t);
        let _ = parse(&json!([1, 2]), "x", &t);
    }

    #[test]
    fn lookup_and_cover_from_a_local_server() {
        use std::io::{Read, Write};
        let t = toc();
        let id = t.disc_id();
        let body = answer(&id).to_string();
        let jpeg = [0xffu8, 0xd8, 0xff, 0xe0, 1, 2, 3];
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut times = Vec::new();
            for i in 0..4 {
                let (mut c, _) = l.accept().unwrap();
                times.push(Instant::now());
                let mut b = [0u8; 4096];
                let n = c.read(&mut b).unwrap();
                let req = String::from_utf8_lossy(&b[..n]).into_owned();
                let resp: Vec<u8> = match i {
                    0 => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes(),
                    1 => b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /img/front.jpg\r\nContent-Length: 0\r\n\r\n".to_vec(),
                    2 => {
                        let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", jpeg.len()).into_bytes();
                        r.extend_from_slice(&jpeg);
                        r
                    }
                    _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                };
                c.write_all(&resp).unwrap();
                seen.push(req);
            }
            (seen, times)
        });
        let c = Client {
            server: format!("http://127.0.0.1:{port}"),
            cover_server: format!("http://127.0.0.1:{port}/"),
            spacing: Duration::from_millis(300),
            ..Client::default()
        };
        let r = c.lookup(&t).unwrap();
        assert_eq!(r.releases.len(), 2);
        assert!(!r.fuzzy);
        let cover = c.front_cover(&r.releases[0].id).unwrap().unwrap();
        assert_eq!(cover, jpeg);
        assert_eq!(c.lookup(&t).unwrap().releases.len(), 0);
        let (seen, times) = h.join().unwrap();
        assert!(seen[0].starts_with(&format!(
            "GET /ws/2/discid/{id}?toc=1+3+30150+150+10150+20150&inc=recordings+artist-credits&fmt=json HTTP/1.1"
        )), "{}", seen[0]);
        assert!(seen[0].contains("User-Agent: drivesalvage/"));
        assert!(seen[0].contains("( https://github.com/ebjerk01/drivesalvage )"));
        assert!(seen[1].starts_with("GET /release/11111111-2222-3333-4444-555555555555/front-500 "));
        assert!(seen[2].starts_with("GET /img/front.jpg "));
        // Requests are spaced (the redirect is part of one request).
        assert!(times[1] - times[0] >= Duration::from_millis(250));
        assert!(times[3] - times[1] >= Duration::from_millis(250));
        assert!(c.front_cover("../x").is_err());
    }
}
