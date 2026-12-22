// SPDX-License-Identifier: GPL-3.0-or-later
//! ROM management DAT files, as used by redump.org and clrmamepro: reading (the
//! Logiqx XML form and the older clrmamepro text form), writing (XML), and
//! verification of an image's track hashes against a DAT.
//!
//! XML: a `datafile` element with a `header` (name, description, version, date,
//! author, homepage, url, comment) and `game` (or `machine`) elements, each with
//! a `description`, an optional `category` and `rom` elements carrying `name`,
//! `size`, `crc`, `md5` and `sha1` attributes. Text: `clrmamepro ( name "..." ... )`
//! then `game ( name "..." rom ( name "..." size N crc X md5 X sha1 X ) )`.
//!
//! Matching: a track matches a ROM when the sizes agree and every hash both sides
//! have agrees (at least one hash must be compared). The image is verified when
//! one game's data files (all its ROMs but the cue sheet) match the image's
//! tracks one to one.
//!
//! Provenance: the Logiqx "ROM Management Datafile" DTD (datafile.dtd) and the
//! clrmamepro DAT text format as published with those tools and in redump.org's
//! downloadable DATs (format only; no DAT content is included here). Original
//! code.

use std::fmt::Write as _;

use serde::Serialize;

use crate::hash::{Digests, HashReport};

/// Largest DAT file read.
pub const MAX_DAT: u64 = 512 << 20;

/// A DAT header.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Header {
    /// Name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Version.
    pub version: String,
    /// Date.
    pub date: String,
    /// Author.
    pub author: String,
    /// Homepage.
    pub homepage: String,
    /// URL.
    pub url: String,
    /// Comment.
    pub comment: String,
}

/// A file of a game.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Rom {
    /// File name.
    pub name: String,
    /// Bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// CRC-32 (lowercase hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crc: Option<String>,
    /// MD5 (lowercase hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// SHA-1 (lowercase hex).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
}

impl Rom {
    /// Whether this is a cue sheet (not a data file).
    pub fn is_cue(&self) -> bool {
        self.name.to_ascii_lowercase().ends_with(".cue")
    }

    /// Whether `d` matches: same size and every hash both have agrees, with at
    /// least one hash compared.
    pub fn matches(&self, d: &Digests) -> bool {
        if self.size.is_some_and(|s| s != d.size) {
            return false;
        }
        let mut compared = 0;
        for (mine, theirs) in [
            (&self.crc, &d.crc32),
            (&self.md5, &d.md5),
            (&self.sha1, &d.sha1),
        ] {
            if let Some(m) = mine {
                if !m.eq_ignore_ascii_case(theirs) {
                    return false;
                }
                compared += 1;
            }
        }
        compared > 0
    }
}

/// A game (one disc).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Game {
    /// Name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Files.
    pub roms: Vec<Rom>,
}

/// A DAT.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Dat {
    /// Header.
    pub header: Header,
    /// Games.
    pub games: Vec<Game>,
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|&e| e <= 12) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && c != '\t' && c != '\n' => {
                let _ = write!(o, "&#{};", c as u32);
            }
            c => o.push(c),
        }
    }
    o
}

/// One XML tag: name, attributes, whether it closes, whether it is empty.
struct Tag {
    name: String,
    attrs: Vec<(String, String)>,
    closing: bool,
    empty: bool,
}

fn parse_tag(body: &str) -> Option<Tag> {
    let (closing, body) = match body.strip_prefix('/') {
        Some(b) => (true, b),
        None => (false, body),
    };
    let (empty, body) = match body.strip_suffix('/') {
        Some(b) => (true, b),
        None => (false, body),
    };
    let body = body.trim();
    let name_end = body.find(|c: char| c.is_whitespace()).unwrap_or(body.len());
    let name = body[..name_end].to_string();
    if name.is_empty() {
        return None;
    }
    let mut attrs = Vec::new();
    let mut rest = body[name_end..].trim_start();
    while !rest.is_empty() {
        let eq = rest.find('=')?;
        let key = rest[..eq].trim().to_string();
        rest = rest[eq + 1..].trim_start();
        let q = rest.chars().next()?;
        if q != '"' && q != '\'' {
            return None;
        }
        let end = rest[1..].find(q)? + 1;
        attrs.push((key, unescape(&rest[1..end])));
        rest = rest[end + 1..].trim_start();
    }
    Some(Tag {
        name,
        attrs,
        closing,
        empty,
    })
}

fn attr<'a>(t: &'a Tag, k: &str) -> Option<&'a str> {
    t.attrs
        .iter()
        .find(|(a, _)| a == k)
        .map(|(_, v)| v.as_str())
}

fn hash_value(s: Option<&str>) -> Option<String> {
    s.map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_hexdigit()))
}

fn rom_from(t: &Tag) -> Rom {
    Rom {
        name: attr(t, "name").unwrap_or_default().to_string(),
        size: attr(t, "size").and_then(|s| s.trim().parse().ok()),
        crc: hash_value(attr(t, "crc")),
        md5: hash_value(attr(t, "md5")),
        sha1: hash_value(attr(t, "sha1")),
    }
}

fn parse_xml(text: &str) -> Result<Dat, String> {
    let mut dat = Dat::default();
    let mut stack: Vec<String> = Vec::new();
    let mut game: Option<Game> = None;
    let mut pos = 0;
    let mut text_start = 0;
    let mut saw_datafile = false;
    while let Some(lt) = text[pos..].find('<').map(|i| i + pos) {
        let content = unescape(text[text_start..lt].trim());
        if text[lt..].starts_with("<!--") {
            pos = text[lt..]
                .find("-->")
                .map(|i| lt + i + 3)
                .ok_or("unclosed comment")?;
            text_start = pos;
            continue;
        }
        if text[lt..].starts_with("<![CDATA[") {
            pos = text[lt..]
                .find("]]>")
                .map(|i| lt + i + 3)
                .ok_or("unclosed CDATA")?;
            continue;
        }
        let gt = text[lt..].find('>').map(|i| lt + i).ok_or("unclosed tag")?;
        let body = &text[lt + 1..gt];
        pos = gt + 1;
        text_start = pos;
        if body.starts_with('?') || body.starts_with('!') {
            continue;
        }
        let tag = parse_tag(body).ok_or_else(|| {
            let line = text[..lt].matches('\n').count() + 1;
            format!(
                "line {line}: malformed tag <{}>",
                body.chars().take(40).collect::<String>()
            )
        })?;
        if tag.closing {
            // Text content of the element being closed.
            let parent = stack.iter().rev().nth(1).map(String::as_str);
            match (parent, tag.name.as_str()) {
                (Some("header"), n) => {
                    let h = &mut dat.header;
                    let f = match n {
                        "name" => Some(&mut h.name),
                        "description" => Some(&mut h.description),
                        "version" => Some(&mut h.version),
                        "date" => Some(&mut h.date),
                        "author" => Some(&mut h.author),
                        "homepage" => Some(&mut h.homepage),
                        "url" => Some(&mut h.url),
                        "comment" => Some(&mut h.comment),
                        _ => None,
                    };
                    if let Some(f) = f {
                        *f = content;
                    }
                }
                (Some("game" | "machine"), "description") => {
                    if let Some(g) = game.as_mut() {
                        g.description = content;
                    }
                }
                (Some("game" | "machine"), "category") => {
                    if let Some(g) = game.as_mut() {
                        g.category = Some(content);
                    }
                }
                _ => {}
            }
            if matches!(tag.name.as_str(), "game" | "machine") {
                if let Some(g) = game.take() {
                    dat.games.push(g);
                }
            }
            if stack.last() == Some(&tag.name) {
                stack.pop();
            } else {
                let line = text[..lt].matches('\n').count() + 1;
                return Err(format!("line {line}: </{}> closes nothing open", tag.name));
            }
            continue;
        }
        match tag.name.as_str() {
            "datafile" => saw_datafile = true,
            "game" | "machine" => {
                game = Some(Game {
                    name: attr(&tag, "name").unwrap_or_default().to_string(),
                    ..Game::default()
                });
            }
            "rom" => {
                if let Some(g) = game.as_mut() {
                    g.roms.push(rom_from(&tag));
                }
            }
            _ => {}
        }
        if !tag.empty {
            if stack.len() > 64 {
                return Err("elements nested more than 64 deep".into());
            }
            stack.push(tag.name);
        } else if matches!(tag.name.as_str(), "game" | "machine") {
            if let Some(g) = game.take() {
                dat.games.push(g);
            }
        }
    }
    if !saw_datafile {
        return Err("no <datafile> element".into());
    }
    Ok(dat)
}

/// Tokens of the clrmamepro text form.
fn tokens(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut it = text.char_indices().peekable();
    while let Some((_, c)) = it.next() {
        match c {
            c if c.is_whitespace() => {}
            '(' | ')' => out.push(c.to_string()),
            '"' => {
                let mut s = String::new();
                let mut closed = false;
                for (_, d) in it.by_ref() {
                    if d == '"' {
                        closed = true;
                        break;
                    }
                    s.push(d);
                }
                if !closed {
                    return Err("unclosed quoted string".into());
                }
                out.push(format!("\"{s}"));
            }
            c => {
                let mut s = c.to_string();
                while let Some(&(_, d)) = it.peek() {
                    if d.is_whitespace() || d == '(' || d == ')' {
                        break;
                    }
                    s.push(d);
                    it.next();
                }
                out.push(s);
            }
        }
    }
    Ok(out)
}

fn word(t: &str) -> &str {
    t.strip_prefix('"').unwrap_or(t)
}

fn parse_text(text: &str) -> Result<Dat, String> {
    let t = tokens(text)?;
    let mut dat = Dat::default();
    let mut i = 0;
    // Reads `( key value ... )` at `i` (just after the opening parenthesis) into
    // pairs; a nested group is returned as (key, "(" ) with its own pairs.
    fn group(t: &[String], i: &mut usize, depth: usize) -> Result<Vec<(String, Item)>, String> {
        if depth > 8 {
            return Err("groups nested too deep".into());
        }
        let mut v = Vec::new();
        while *i < t.len() {
            if t[*i] == ")" {
                *i += 1;
                return Ok(v);
            }
            let key = word(&t[*i]).to_string();
            *i += 1;
            match t.get(*i).map(String::as_str) {
                Some("(") => {
                    *i += 1;
                    v.push((key, Item::Group(group(t, i, depth + 1)?)));
                }
                Some(")") | None => v.push((key, Item::Value(String::new()))),
                Some(x) => {
                    v.push((key, Item::Value(word(x).to_string())));
                    *i += 1;
                }
            }
        }
        Err("unclosed group".into())
    }
    enum Item {
        Value(String),
        Group(Vec<(String, Item)>),
    }
    let val = |g: &[(String, Item)], k: &str| -> Option<String> {
        g.iter().find_map(|(a, b)| match b {
            Item::Value(v) if a == k => Some(v.clone()),
            _ => None,
        })
    };
    let mut any = false;
    while i < t.len() {
        let key = word(&t[i]).to_string();
        i += 1;
        if t.get(i).map(String::as_str) != Some("(") {
            return Err(format!("'{key}' is not followed by a group"));
        }
        i += 1;
        let g = group(&t, &mut i, 0)?;
        any = true;
        match key.as_str() {
            "clrmamepro" => {
                let h = &mut dat.header;
                h.name = val(&g, "name").unwrap_or_default();
                h.description = val(&g, "description").unwrap_or_default();
                h.version = val(&g, "version").unwrap_or_default();
                h.author = val(&g, "author").unwrap_or_default();
                h.homepage = val(&g, "homepage").unwrap_or_default();
                h.url = val(&g, "url").unwrap_or_default();
                h.comment = val(&g, "comment").unwrap_or_default();
            }
            "game" | "machine" | "resource" => {
                let mut game = Game {
                    name: val(&g, "name").unwrap_or_default(),
                    description: val(&g, "description").unwrap_or_default(),
                    category: val(&g, "category"),
                    roms: Vec::new(),
                };
                for (k, item) in &g {
                    if let ("rom", Item::Group(r)) = (k.as_str(), item) {
                        game.roms.push(Rom {
                            name: val(r, "name").unwrap_or_default(),
                            size: val(r, "size").and_then(|s| s.parse().ok()),
                            crc: hash_value(val(r, "crc").as_deref()),
                            md5: hash_value(val(r, "md5").as_deref()),
                            sha1: hash_value(val(r, "sha1").as_deref()),
                        });
                    }
                }
                dat.games.push(game);
            }
            _ => {}
        }
    }
    if !any {
        return Err("empty DAT".into());
    }
    Ok(dat)
}

/// Parses a DAT in either form.
pub fn parse(text: &str) -> Result<Dat, String> {
    let t = text.trim_start_matches('\u{feff}').trim_start();
    if t.starts_with('<') {
        parse_xml(t)
    } else {
        parse_text(t)
    }
}

/// Writes `dat` as Logiqx XML.
pub fn to_xml(dat: &Dat) -> String {
    let mut o = String::new();
    o.push_str("<?xml version=\"1.0\"?>\n");
    o.push_str(
        "<!DOCTYPE datafile PUBLIC \"-//Logiqx//DTD ROM Management Datafile//EN\" \
         \"http://www.logiqx.com/Dats/datafile.dtd\">\n",
    );
    o.push_str("<datafile>\n\t<header>\n");
    let h = &dat.header;
    for (k, v) in [
        ("name", &h.name),
        ("description", &h.description),
        ("version", &h.version),
        ("date", &h.date),
        ("author", &h.author),
        ("homepage", &h.homepage),
        ("url", &h.url),
        ("comment", &h.comment),
    ] {
        if !v.is_empty() || k == "name" || k == "description" {
            let _ = writeln!(o, "\t\t<{k}>{}</{k}>", escape(v));
        }
    }
    o.push_str("\t</header>\n");
    for g in &dat.games {
        let _ = writeln!(o, "\t<game name=\"{}\">", escape(&g.name));
        if let Some(c) = &g.category {
            let _ = writeln!(o, "\t\t<category>{}</category>", escape(c));
        }
        let _ = writeln!(
            o,
            "\t\t<description>{}</description>",
            escape(&g.description)
        );
        for r in &g.roms {
            let _ = write!(o, "\t\t<rom name=\"{}\"", escape(&r.name));
            if let Some(s) = r.size {
                let _ = write!(o, " size=\"{s}\"");
            }
            for (k, v) in [("crc", &r.crc), ("md5", &r.md5), ("sha1", &r.sha1)] {
                if let Some(v) = v {
                    let _ = write!(o, " {k}=\"{v}\"");
                }
            }
            o.push_str("/>\n");
        }
        o.push_str("\t</game>\n");
    }
    o.push_str("</datafile>\n");
    o
}

fn rom_of(name: &str, d: &Digests) -> Rom {
    Rom {
        name: name.to_string(),
        size: Some(d.size),
        crc: Some(d.crc32.clone()),
        md5: Some(d.md5.clone()),
        sha1: Some(d.sha1.clone()),
    }
}

/// A one-game DAT for the hashes in `r`.
pub fn from_hashes(r: &HashReport, header: Header) -> Dat {
    let mut roms: Vec<Rom> = Vec::new();
    if let Some(c) = &r.cue {
        roms.push(rom_of(&c.rom_name, &c.digests));
    }
    for t in &r.tracks {
        roms.push(rom_of(&t.rom_name, &t.digests));
    }
    Dat {
        header,
        games: vec![Game {
            name: r.game.clone(),
            description: r.game.clone(),
            category: None,
            roms,
        }],
    }
}

/// The outcome for one track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackStatus {
    /// It matches a file of the verified game.
    Match,
    /// It matches files of the DAT, but not of the best game.
    MatchElsewhere,
    /// No file of the DAT has its size and hashes.
    NoMatch,
}

/// The verification of one track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackVerify {
    /// Track number.
    pub number: u8,
    /// Its digests.
    pub digests: Digests,
    /// Outcome.
    pub status: TrackStatus,
    /// (game, file) pairs it matches, at most 8.
    pub matches: Vec<(String, String)>,
    /// The best game's file expected at this position, when the track does not
    /// match it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<Rom>,
}

/// The result of [`verify`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// Image.
    pub image: String,
    /// DAT name (from its header).
    pub dat: String,
    /// Games in the DAT.
    pub games: usize,
    /// The game most of the tracks match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    /// Per track.
    pub tracks: Vec<TrackVerify>,
    /// The cue sheet: whether it matches the game's (informational; a cue sheet
    /// written by another tool differs in text but not in content).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cue_matches: Option<bool>,
    /// Whether every track matches the game and the game has no other data file.
    pub verified: bool,
    /// Observations.
    pub notes: Vec<String>,
}

/// Checks the tracks of `r` against `dat`.
pub fn verify(r: &HashReport, dat: &Dat) -> VerifyReport {
    let mut per_game = vec![0usize; dat.games.len()];
    let mut found: Vec<Vec<(usize, usize)>> = Vec::new();
    for t in &r.tracks {
        let mut hits = Vec::new();
        for (gi, g) in dat.games.iter().enumerate() {
            for (ri, rom) in g.roms.iter().enumerate() {
                if !rom.is_cue() && rom.matches(&t.digests) {
                    hits.push((gi, ri));
                }
            }
        }
        let mut games: Vec<usize> = hits.iter().map(|h| h.0).collect();
        games.dedup();
        for g in games {
            per_game[g] += 1;
        }
        found.push(hits);
    }
    let best = per_game
        .iter()
        .enumerate()
        .filter(|(_, &n)| n > 0)
        .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(&a.0)))
        .map(|(i, _)| i);
    let mut tracks = Vec::new();
    let mut notes = Vec::new();
    let data_roms: Vec<&Rom> = best
        .map(|b| dat.games[b].roms.iter().filter(|r| !r.is_cue()).collect())
        .unwrap_or_default();
    for (k, (t, hits)) in r.tracks.iter().zip(&found).enumerate() {
        let in_best = best.is_some_and(|b| hits.iter().any(|h| h.0 == b));
        let status = if in_best {
            TrackStatus::Match
        } else if !hits.is_empty() {
            TrackStatus::MatchElsewhere
        } else {
            TrackStatus::NoMatch
        };
        let expected = if in_best {
            None
        } else {
            data_roms.get(k).map(|r| (*r).clone())
        };
        tracks.push(TrackVerify {
            number: t.number,
            digests: t.digests.clone(),
            status,
            matches: hits
                .iter()
                .take(8)
                .map(|&(g, ri)| {
                    (
                        dat.games[g].name.clone(),
                        dat.games[g].roms[ri].name.clone(),
                    )
                })
                .collect(),
            expected,
        });
    }
    let all = !tracks.is_empty() && tracks.iter().all(|t| t.status == TrackStatus::Match);
    let verified = all && data_roms.len() == r.tracks.len();
    if all && !verified {
        notes.push(format!(
            "every track matches, but the game lists {} data files and the image has {} \
             tracks",
            data_roms.len(),
            r.tracks.len()
        ));
    }
    if !r.complete {
        notes.push("the image is missing sectors".into());
    }
    let cue_matches = match (best, &r.cue) {
        (Some(b), Some(c)) => dat.games[b]
            .roms
            .iter()
            .find(|x| x.is_cue())
            .map(|x| x.matches(&c.digests)),
        _ => None,
    };
    if cue_matches == Some(false) {
        notes.push(
            "the cue sheet differs from the DAT's (the text may differ while the layout is the \
             same; only the tracks decide the result)"
                .into(),
        );
    }
    VerifyReport {
        image: r.image.clone(),
        dat: dat.header.name.clone(),
        games: dat.games.len(),
        game: best.map(|b| dat.games[b].name.clone()),
        tracks,
        cue_matches,
        verified,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::testutil::mutations;

    const XML: &str = r#"<?xml version="1.0"?>
<!DOCTYPE datafile PUBLIC "-//Logiqx//DTD ROM Management Datafile//EN" "http://www.logiqx.com/Dats/datafile.dtd">
<datafile>
	<header>
		<name>Test - Discs</name>
		<description>Test &amp; more</description>
		<version>1</version>
	</header>
	<!-- a comment -->
	<game name="Disc A">
		<category>Games</category>
		<description>Disc A</description>
		<rom name="Disc A.cue" size="10" crc="00000000"/>
		<rom name="Disc A (Track 1).bin" size="3" crc="352441C2" md5="900150983cd24fb0d6963f7d28e17f72" sha1="a9993e364706816aba3e25717850c26c9cd0d89d"/>
	</game>
</datafile>
"#;

    fn abc() -> Digests {
        let mut h = crate::hash::Hasher::new();
        h.update(b"abc");
        h.finish()
    }

    #[test]
    fn xml_round_trip() {
        let d = parse(XML).unwrap();
        assert_eq!(d.header.description, "Test & more");
        assert_eq!(d.games.len(), 1);
        assert_eq!(d.games[0].category.as_deref(), Some("Games"));
        assert_eq!(d.games[0].roms[1].crc.as_deref(), Some("352441c2"));
        assert!(d.games[0].roms[1].matches(&abc()));
        let again = parse(&to_xml(&d)).unwrap();
        assert_eq!(again, d);
    }

    #[test]
    fn text_form() {
        let t = r#"clrmamepro (
	name "Test"
	description "Test DAT"
)
game (
	name "Disc A"
	description "Disc A"
	rom ( name "Disc A (Track 1).bin" size 3 crc 352441c2 sha1 a9993e364706816aba3e25717850c26c9cd0d89d )
)"#;
        let d = parse(t).unwrap();
        assert_eq!(d.header.name, "Test");
        assert_eq!(d.games[0].roms[0].size, Some(3));
        assert!(d.games[0].roms[0].matches(&abc()));
    }

    #[test]
    fn mismatch_rules() {
        let mut r = Rom {
            name: "x".into(),
            size: Some(3),
            ..Rom::default()
        };
        assert!(!r.matches(&abc()), "no hash to compare");
        r.sha1 = Some("a9993e364706816aba3e25717850c26c9cd0d89d".into());
        assert!(r.matches(&abc()));
        r.crc = Some("00000000".into());
        assert!(!r.matches(&abc()));
    }

    #[test]
    fn hostile_dats_do_not_panic() {
        for m in mutations(XML.as_bytes(), 1, 500) {
            let _ = parse(&String::from_utf8_lossy(&m));
        }
        let deep = "a (".repeat(1000);
        assert!(parse(&deep).is_err());
        let deep = "<datafile>".to_string() + &"<x>".repeat(1000);
        assert!(parse(&deep).is_err());
    }
}
