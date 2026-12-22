// SPDX-License-Identifier: GPL-3.0-or-later
//! Exports of the catalogue: a static HTML index for browsing the archive on
//! any computer, offline, and a CSV of every file.
//!
//! The HTML is one `index.html` (plain HTML and CSS, a small inline script
//! for the search box and type filter; it works without the script, showing
//! everything) and a `thumbs/` folder with the thumbnails. When the export
//! folder is directly inside the library, file names link to the extracted
//! copies (`../<disc folder>/files/...`).
//!
//! Provenance: original code. HTML per the WHATWG HTML Living Standard
//! (escaping of text and attribute values, `details`/`summary`); CSV per RFC
//! 4180 (fields with commas, quotes or line breaks are quoted, quotes
//! doubled).

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use crate::fsutil::write_atomic;
use crate::library::Library;
use crate::model::{Entry, Kind};
use crate::{clock, Result};

/// Escapes text for HTML element content and quoted attribute values.
pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c if c.is_control() && c != '\n' && c != '\t' => o.push('\u{fffd}'),
            c => o.push(c),
        }
    }
    o
}

/// Percent-encodes a relative path for an `href` (RFC 3986 path segments).
fn href(path: &str) -> String {
    let mut o = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            o.push(b as char);
        } else {
            let _ = write!(o, "%{b:02X}");
        }
    }
    o
}

/// Bytes in plain units (decimal, as file managers show them).
pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["bytes", "kB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i + 1 < U.len() {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} bytes")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

const STYLE: &str = "\
:root{color-scheme:light dark;--fg:#1d1d1f;--bg:#fafafa;--card:#fff;--line:#ddd;--dim:#666;--ok:#1a7f37;--bad:#b42318;--warn:#9a6700}
@media(prefers-color-scheme:dark){:root{--fg:#eee;--bg:#1b1b1d;--card:#26262a;--line:#3a3a40;--dim:#aaa;--ok:#5cc878;--bad:#ff8a80;--warn:#e3b341}}
*{box-sizing:border-box}body{margin:0;font:15px/1.45 system-ui,sans-serif;color:var(--fg);background:var(--bg)}
header{position:sticky;top:0;background:var(--bg);border-bottom:1px solid var(--line);padding:12px 20px;z-index:1}
h1{margin:0 0 4px;font-size:22px}header p{margin:0 0 8px;color:var(--dim)}
.tools{display:flex;gap:10px;flex-wrap:wrap;align-items:center}
#q{flex:1 1 280px;font:inherit;padding:7px 10px;border:1px solid var(--line);border-radius:8px;background:var(--card);color:var(--fg)}
select{font:inherit;padding:6px;border-radius:8px}
main{padding:16px 20px;display:grid;gap:14px}
.disc{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:14px 16px}
.disc h2{margin:0;font-size:18px}.meta,.folder{color:var(--dim);margin:4px 0}
.thumbs{display:flex;gap:6px;flex-wrap:wrap;margin-bottom:8px}.thumbs img{height:90px;border-radius:6px;border:1px solid var(--line)}
.badge{font-size:12px;font-weight:600;padding:2px 8px;border-radius:10px;border:1px solid currentColor;vertical-align:middle;margin-left:6px}
.complete{color:var(--ok)}.damaged,.interrupted{color:var(--bad)}.copy{color:var(--warn)}
.verdict{margin:6px 0}.notes{white-space:pre-wrap;border-left:3px solid var(--line);padding-left:8px}
table{border-collapse:collapse;width:100%;font-size:14px}td,th{text-align:left;padding:3px 8px;border-bottom:1px solid var(--line)}
td.n{text-align:right;white-space:nowrap}summary{cursor:pointer;margin-top:6px}
.st-damaged,.st-unknown{color:var(--bad)}
.hidden{display:none}
";

const SCRIPT: &str = "\
(function(){var q=document.getElementById('q'),k=document.getElementById('kind'),r=document.getElementById('retry'),c=document.getElementById('count');
function run(){var w=q.value.toLowerCase().split(/\\s+/).filter(Boolean),kind=k.value,shown=0;
document.querySelectorAll('section.disc').forEach(function(s){var t=s.dataset.text,rest=w.filter(function(x){return t.indexOf(x)<0}),any=0;
s.querySelectorAll('tr.f').forEach(function(tr){var ok=(!kind||tr.dataset.kind==kind)&&rest.every(function(x){return tr.dataset.text.indexOf(x)>=0});tr.classList.toggle('hidden',!ok);if(ok)any++});
var show=(rest.length==0&&!kind)||any>0;if(r.checked&&s.dataset.state=='complete')show=false;s.classList.toggle('hidden',!show);
var d=s.querySelector('details');if(d)d.open=show&&(rest.length>0||!!kind)&&any>0;if(show)shown++});
c.textContent=shown+' shown';}
[q,k,r].forEach(function(e){e.addEventListener('input',run);e.addEventListener('change',run)});run();})();
";

/// Writes the HTML index into `dir` (created; must be new or empty unless
/// `force`, which replaces `index.html` and the thumbnails).
pub fn html(lib: &Library, entries: &[Entry], dir: &Path, force: bool) -> Result<usize> {
    if dir.exists() {
        let busy = fs::read_dir(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .next()
            .is_some();
        if busy && !force {
            return Err(format!(
                "{} exists and is not empty; choose a new folder or pass --force",
                dir.display()
            ));
        }
    }
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // Links to the extracted files work when the export sits in the library.
    let inside = dir
        .canonicalize()
        .ok()
        .and_then(|d| d.parent().map(Path::to_path_buf))
        .zip(lib.root().canonicalize().ok())
        .is_some_and(|(p, r)| p == r);
    let files: u64 = entries.iter().map(|e| e.file_count).sum();
    let bytes: u64 = entries.iter().map(|e| e.total_bytes).sum();
    let retry = entries
        .iter()
        .filter(|e| e.record.state.needs_pass())
        .count();
    let mut h = String::new();
    let _ = write!(
        h,
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"generator\" content=\"drivesalvage archive export\">\n\
         <title>Disc archive: {} discs</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n<header>\n\
         <h1>Disc archive</h1>\n<p>{} discs · {} files · {}{} · exported {}</p>\n<div class=\"tools\">\
         <input id=\"q\" type=\"search\" placeholder=\"Search: disc label, file name, year (2004)…\" aria-label=\"Search\">\
         <select id=\"kind\" aria-label=\"File type\"><option value=\"\">All files</option>",
        entries.len(),
        entries.len(),
        files,
        human(bytes),
        if retry > 0 {
            format!(" · {retry} need another pass")
        } else {
            String::new()
        },
        esc(&clock::now_rfc3339()[..10])
    );
    for k in Kind::ALL {
        let _ = write!(h, "<option value=\"{0}\">{0}s</option>", k.name());
    }
    h.push_str(
        "</select><label><input id=\"retry\" type=\"checkbox\"> Only discs that need another pass</label>\
         <span id=\"count\"></span></div>\n</header>\n<main>\n",
    );
    for e in entries {
        let r = &e.record;
        let mut text = vec![
            r.id.clone(),
            r.label.clone(),
            r.title.clone().unwrap_or_default(),
            r.notes.clone().unwrap_or_default(),
            r.archived.clone(),
        ];
        if let Some(v) = &r.volume {
            text.push(v.id.clone());
            text.push(v.created.clone().unwrap_or_default());
        }
        let _ = writeln!(
            h,
            "<section class=\"disc\" id=\"d-{}\" data-state=\"{}\" data-text=\"{}\">",
            esc(&r.id),
            r.state.name(),
            esc(&text.join(" ").to_lowercase())
        );
        if !e.thumbnails.is_empty() {
            h.push_str("<div class=\"thumbs\">");
            for t in &e.thumbnails {
                let src = lib.catalogue_dir().join(&t.image);
                let dst = dir.join(&t.image);
                if let Ok(png) = fs::read(&src) {
                    write_atomic(&dst, &png)?;
                    let _ = write!(
                        h,
                        "<img src=\"{}\" alt=\"{}\" title=\"{}\" loading=\"lazy\">",
                        esc(&href(&t.image)),
                        esc(t.file.rsplit('/').next().unwrap_or(&t.file)),
                        esc(&t.file)
                    );
                }
            }
            h.push_str("</div>\n");
        }
        let _ = writeln!(
            h,
            "<h2>{}<span class=\"badge {}\">{}</span>{}</h2>",
            esc(e.name()),
            r.state.name(),
            esc(r.state.describe()),
            match &r.copy_of {
                Some(c) => format!(
                    "<span class=\"badge copy\">another copy of {}</span>",
                    esc(c)
                ),
                None => String::new(),
            }
        );
        let mut meta = vec![
            r.profile.clone().unwrap_or_else(|| r.medium.to_uppercase()),
            format!("{} files", e.file_count),
            human(e.total_bytes),
        ];
        for (k, n) in &e.kinds {
            if *k != Kind::Other {
                meta.push(format!("{n} {}s", k.name()));
            }
        }
        if !e.audio_tracks.is_empty() {
            meta.push(format!("{} audio tracks", e.audio_tracks.len()));
        }
        match (&e.first_date, &e.last_date) {
            (Some(a), Some(b)) if a != b => meta.push(format!("files from {a} to {b}")),
            (Some(a), _) => meta.push(format!("files from {a}")),
            _ => {}
        }
        meta.push(format!(
            "archived {}",
            r.archived.get(..10).unwrap_or(&r.archived)
        ));
        meta.push(format!("id {}", r.id));
        let _ = writeln!(h, "<p class=\"meta\">{}</p>", esc(&meta.join(" · ")));
        if r.label != e.name() {
            let _ = writeln!(h, "<p class=\"meta\">Volume label: {}</p>", esc(&r.label));
        }
        let _ = writeln!(h, "<p class=\"verdict\">{}</p>", esc(&r.verdict));
        if let Some(n) = r.notes.as_deref().filter(|n| !n.is_empty()) {
            let _ = writeln!(h, "<p class=\"notes\">{}</p>", esc(n));
        }
        let _ = writeln!(
            h,
            "<p class=\"folder\">Folder: <code>{}</code></p>",
            esc(&e.folder)
        );
        if !e.files.is_empty() {
            let _ = write!(
                h,
                "<details><summary>Files ({})</summary>\n<table><thead><tr><th>File</th>\
                 <th>Size</th><th>Date</th><th>State</th></tr></thead><tbody>\n",
                e.file_count
            );
            for f in &e.files {
                let name = match (&f.copy, inside) {
                    (Some(c), true) => format!(
                        "<a href=\"{}\">{}</a>",
                        esc(&href(&format!("../{}/{c}", e.folder))),
                        esc(&f.path)
                    ),
                    _ => esc(&f.path),
                };
                let date = f
                    .mtime
                    .as_deref()
                    .map(|m| m.get(..10).unwrap_or(m))
                    .unwrap_or("");
                let _ = writeln!(
                    h,
                    "<tr class=\"f\" data-kind=\"{}\" data-text=\"{}\"><td>{name}</td>\
                     <td class=\"n\">{}</td><td>{}</td><td class=\"st-{}\">{}</td></tr>",
                    f.kind.name(),
                    esc(&format!("{} {}", f.path, f.mtime.as_deref().unwrap_or("")).to_lowercase()),
                    esc(&human(f.size)),
                    esc(date),
                    esc(&f.status),
                    esc(&f.status)
                );
            }
            h.push_str("</tbody></table></details>\n");
        }
        h.push_str("</section>\n");
    }
    let _ = write!(
        h,
        "</main>\n<script>\n{SCRIPT}</script>\n</body>\n</html>\n"
    );
    write_atomic(&dir.join("index.html"), h.as_bytes())?;
    Ok(entries.len())
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

/// The CSV of every file: one row per file (an audio disc gets one row per
/// track, a disc without files one row).
pub fn csv(entries: &[Entry]) -> String {
    let mut o = String::from(
        "disc_id,disc_name,volume_label,medium,archived,disc_state,path,kind,size,date,sha256,file_state\r\n",
    );
    for e in entries {
        let r = &e.record;
        let head = [
            r.id.as_str(),
            e.name(),
            r.label.as_str(),
            r.medium.as_str(),
            r.archived.as_str(),
            r.state.name(),
        ]
        .map(csv_field)
        .join(",");
        let mut rows = 0;
        for f in &e.files {
            let _ = write!(
                o,
                "{head},{},{},{},{},{},{}\r\n",
                csv_field(&f.path),
                f.kind.name(),
                f.size,
                csv_field(f.mtime.as_deref().unwrap_or("")),
                f.sha256.as_deref().unwrap_or(""),
                csv_field(&f.status)
            );
            rows += 1;
        }
        for t in &e.audio_tracks {
            let _ = write!(
                o,
                "{head},track {:02},audio,{},,,\r\n",
                t.number,
                t.sectors * 2352
            );
            rows += 1;
        }
        if rows == 0 {
            let _ = write!(o, "{head},,,,,,\r\n");
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        assert_eq!(
            esc("<a href=\"x\">&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;&lt;/a&gt;"
        );
        assert_eq!(href("a b/ø#.jpg"), "a%20b/%C3%B8%23.jpg");
        assert_eq!(csv_field("a,\"b\""), "\"a,\"\"b\"\"\"");
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(human(999), "999 bytes");
        assert_eq!(human(1_500_000), "1.5 MB");
    }
}
