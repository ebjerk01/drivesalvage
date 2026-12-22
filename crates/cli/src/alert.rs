// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage alert`: test, send and configure alerts (docs/ALERTS.md).
//!
//! Provenance: original code over the `drivesalvage-notify` crate.

use std::fmt::Write as _;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use drivesalvage_notify::config::{self, SECRET_NAMES};
use drivesalvage_notify::{storage, Alert, Config, Event, Outcome, Secrets, Sink, Target};
use serde_json::json;

use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
drivesalvage alert: tell you when a disc or a batch needs you

    drivesalvage alert test [--sink desktop|ntfy|webhook|email]... [--json]
    drivesalvage alert send EVENT TITLE [MESSAGE] [--disc ID] [--library DIR]
                            [--drive DEV] [--json]
    drivesalvage alert storage DIR [--min-gb N] [--send] [--json]
    drivesalvage alert events [--json]
    drivesalvage alert config [show] [--json]
    drivesalvage alert config set KEY VALUE
    drivesalvage alert config secret NAME      (reads the value from standard input)
    drivesalvage alert config path

Sinks: desktop notifications are on when a desktop session exists (set
`desktop` to on, off or auto). ntfy, webhook and email are off until you
switch them on; they are the only alert sinks that use the network.

test     Send a test alert to every sink that is on, or to the --sink named
         (also when it is off, to try its settings before switching it on).
send     Send an alert for EVENT (see `alert events`) to the sinks that are on,
         if that event is switched on. For scripts and other programs.
storage  Check the free space where DIR is (default limit: storage-min-gb);
         --send raises the storage-low alert when it is below.
config   Show or change the settings (alerts.json) and secrets
         (alerts-secrets.json, readable only by you, never shown).

Keys for `config set`:
    desktop on|off|auto, storage-min-gb N, events.EVENT on|off,
    ntfy.enabled, ntfy.server URL, ntfy.topic NAME,
    webhook.enabled, webhook.url URL,
    email.enabled, email.server HOST, email.port N,
    email.security starttls|tls|none, email.username NAME,
    email.from ADDRESS, email.to ADDRESS[,ADDRESS...]
Secrets: smtp-password, ntfy-token, webhook-token. Example:
    printf '%s' \"$TOKEN\" | drivesalvage alert config secret ntfy-token
An empty value removes a secret.

Options: --config DIR uses another settings folder (default
$XDG_CONFIG_HOME/drivesalvage).";

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

fn envelope(command: &str, result: serde_json::Value) -> String {
    to_json(&json!({
        "tool": TOOL,
        "version": VERSION,
        "command": format!("alert {command}"),
        "result": result,
    }))
}

/// `alert ...` from the command line (secrets are read from standard input).
pub fn run(args: &[String]) -> Done {
    run_with(args, &mut std::io::stdin().lock())
}

/// Any `alert` command, with `input` as standard input (for `config secret`).
pub fn run_with(args: &[String], input: &mut dyn BufRead) -> Done {
    let mut words = Vec::new();
    let mut json = false;
    let mut dir: Option<PathBuf> = None;
    let mut sinks = Vec::new();
    let mut min_gb: Option<u64> = None;
    let mut send_it = false;
    let (mut disc, mut library, mut drive) = (None, None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |f: &str| it.next().cloned().ok_or(format!("{f} needs a value"));
        let r: Result<(), String> = (|| {
            match a.as_str() {
                "-h" | "--help" => return Err(String::new()),
                "--json" => json = true,
                "--send" => send_it = true,
                "--config" => dir = Some(PathBuf::from(val("--config")?)),
                "--sink" => {
                    let v = val("--sink")?;
                    sinks.push(Sink::parse(&v).ok_or(format!(
                        "unknown sink '{v}' (desktop, ntfy, webhook, email)"
                    ))?);
                }
                "--min-gb" => {
                    let v = val("--min-gb")?;
                    min_gb = Some(
                        v.parse()
                            .map_err(|_| format!("--min-gb: '{v}' is not a number"))?,
                    );
                }
                "--disc" => disc = Some(val("--disc")?),
                "--library" => library = Some(val("--library")?),
                "--drive" => drive = Some(val("--drive")?),
                s if s.starts_with("--") => return Err(format!("unknown option {s}")),
                s => words.push(s.to_owned()),
            }
            Ok(())
        })();
        match r {
            Ok(()) => {}
            Err(e) if e.is_empty() => return Done::ok(HELP.into()),
            Err(e) => return usage(e),
        }
    }
    let dir = dir.unwrap_or_else(config::dir);
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    let r = match w.as_slice() {
        [] => return Done::ok(HELP.into()),
        ["test"] => return test(&dir, &sinks, json),
        ["send", event, title, rest @ ..] if rest.len() <= 1 => {
            let Some(e) = Event::parse(event) else {
                return usage(format!("unknown event '{event}' (see `alert events`)"));
            };
            let mut a = Alert::new(e, *title, rest.first().copied().unwrap_or(""));
            a.disc = disc;
            a.library = library;
            a.drive = drive;
            return send(&dir, &a, json);
        }
        ["storage", path] => return storage_cmd(&dir, Path::new(path), min_gb, send_it, json),
        ["events"] => Ok(events(json)),
        ["config"] | ["config", "show"] => show(&dir, json),
        ["config", "path"] => Ok(Done::ok(format!(
            "{}\n{}",
            dir.join(config::CONFIG_FILE).display(),
            dir.join(config::SECRETS_FILE).display()
        ))),
        ["config", "set", key, value] => set(&dir, key, value),
        ["config", "secret", name] => secret(&dir, name, input),
        _ => {
            return usage(format!(
                "alert: unknown or incomplete command '{}'",
                w.join(" ")
            ))
        }
    };
    r.unwrap_or_else(Done::fail)
}

fn outcome_lines(o: &[Outcome]) -> String {
    let mut s = String::new();
    for x in o {
        let _ = writeln!(
            s,
            "{:<8} {}  {}",
            x.sink.name(),
            if x.ok { "ok    " } else { "FAILED" },
            x.detail
        );
    }
    s
}

fn done_for(command: &str, o: Vec<Outcome>, json: bool, empty: &str) -> Done {
    let failed = o.iter().any(|x| !x.ok);
    let out = if json {
        envelope(command, json!({ "sent": o }))
    } else if o.is_empty() {
        empty.to_owned()
    } else {
        outcome_lines(&o)
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(failed),
    }
}

fn test(dir: &Path, sinks: &[Sink], json: bool) -> Done {
    let t = match Target::load(dir) {
        Ok(t) => t,
        Err(e) => return Done::fail(e),
    };
    let a = Alert::test();
    let o: Vec<Outcome> = if sinks.is_empty() {
        t.send(&a)
    } else {
        sinks.iter().map(|s| t.send_to(*s, &a)).collect()
    };
    let mut d = done_for(
        "test",
        o,
        json,
        "No alert sink is on. Switch one on (for example `alert config set desktop on`) \
         or name one with --sink.",
    );
    if d.out.starts_with("No alert sink") {
        d.code = 1;
    }
    d
}

fn send(dir: &Path, a: &Alert, json: bool) -> Done {
    let t = match Target::load(dir) {
        Ok(t) => t,
        Err(e) => return Done::fail(e),
    };
    let note = if t.config.wants(a.event) {
        "No alert sink is on; nothing was sent."
    } else {
        "This event is switched off; nothing was sent."
    };
    done_for("send", t.send(a), json, note)
}

fn storage_cmd(dir: &Path, path: &Path, min_gb: Option<u64>, send_it: bool, json: bool) -> Done {
    let t = match Target::load(dir) {
        Ok(t) => t,
        Err(e) => return Done::fail(e),
    };
    let min = min_gb.unwrap_or(t.config.storage_min_gb);
    let free = match storage::free_bytes(path) {
        Ok(f) => f,
        Err(e) => return Done::fail(e),
    };
    let alert = storage::alert_for(path, free, min);
    let sent = match (&alert, send_it) {
        (Some(a), true) => t.send(a),
        _ => Vec::new(),
    };
    let failed = sent.iter().any(|x| !x.ok);
    let out = if json {
        envelope(
            "storage",
            json!({"path": path, "free_bytes": free, "min_gb": min, "low": alert.is_some(), "sent": sent}),
        )
    } else {
        let mut s = format!(
            "{:.1} GB free where {} is ({}; limit {min} GB)\n",
            free as f64 / 1e9,
            path.display(),
            if alert.is_some() { "LOW" } else { "ok" }
        );
        s.push_str(&outcome_lines(&sent));
        s
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(failed),
    }
}

fn events(json: bool) -> Done {
    if json {
        let v: Vec<_> = Event::ALL
            .iter()
            .map(|e| json!({"event": e.name(), "description": e.describe(), "default_on": e.default_on()}))
            .collect();
        return Done::ok(envelope("events", json!(v)));
    }
    let mut s = String::new();
    for e in Event::ALL {
        let _ = writeln!(
            s,
            "{:<27} {}{}",
            e.name(),
            e.describe(),
            if e.default_on() {
                ""
            } else {
                " (off by default)"
            }
        );
    }
    Done::ok(s)
}

fn show(dir: &Path, json: bool) -> Result<Done, String> {
    let c = Config::load(&dir.join(config::CONFIG_FILE))?;
    let secrets = Secrets::load(&dir.join(config::SECRETS_FILE));
    let set: Vec<&str> = secrets.as_ref().map(|s| s.names_set()).unwrap_or_default();
    if json {
        return Ok(Done::ok(envelope(
            "config",
            json!({"config": c, "secrets_set": set, "secrets_error": secrets.as_ref().err(),
                   "desktop_session": config::desktop_session(),
                   "folder": dir}),
        )));
    }
    let on = |b: bool| if b { "on" } else { "off" };
    let mut s = String::new();
    let _ = writeln!(s, "Settings:  {}", dir.join(config::CONFIG_FILE).display());
    let _ = writeln!(
        s,
        "desktop    {}",
        match c.desktop {
            None => format!(
                "auto ({})",
                if config::desktop_session() {
                    "desktop session found: on"
                } else {
                    "no desktop session: off"
                }
            ),
            Some(b) => on(b).to_owned(),
        }
    );
    let _ = writeln!(
        s,
        "ntfy       {}  server {}  topic {}",
        on(c.ntfy.enabled),
        c.ntfy.server,
        or_unset(&c.ntfy.topic)
    );
    let _ = writeln!(
        s,
        "webhook    {}  url {}",
        on(c.webhook.enabled),
        if c.webhook.url.is_empty() {
            "(not set)"
        } else {
            "(set)"
        }
    );
    let _ = writeln!(
        s,
        "email      {}  server {}:{} ({:?})  login {}  from {}  to {}",
        on(c.email.enabled),
        or_unset(&c.email.server),
        c.email.port,
        c.email.security,
        or_unset(&c.email.username),
        or_unset(&c.email.from),
        if c.email.to.is_empty() {
            "(not set)".to_owned()
        } else {
            c.email.to.join(", ")
        }
    );
    let _ = writeln!(s, "storage    alert below {} GB", c.storage_min_gb);
    let _ = writeln!(s, "events:");
    for e in Event::ALL.into_iter().filter(|e| *e != Event::Test) {
        let _ = writeln!(s, "  {:<27} {}", e.name(), on(c.wants(e)));
    }
    match &secrets {
        Ok(_) => {
            let _ = writeln!(
                s,
                "secrets    {}",
                if set.is_empty() {
                    "none set".to_owned()
                } else {
                    format!("{} set", set.join(", "))
                }
            );
        }
        Err(e) => {
            let _ = writeln!(s, "secrets    NOT USED: {e}");
        }
    }
    Ok(Done::ok(s))
}

fn or_unset(s: &str) -> &str {
    if s.is_empty() {
        "(not set)"
    } else {
        s
    }
}

fn set(dir: &Path, key: &str, value: &str) -> Result<Done, String> {
    let p = dir.join(config::CONFIG_FILE);
    let mut c = Config::load(&p)?;
    c.set(key, value)?;
    c.save(&p)?;
    Ok(Done::ok(format!("{key} set")))
}

fn secret(dir: &Path, name: &str, input: &mut dyn BufRead) -> Result<Done, String> {
    if !SECRET_NAMES.contains(&name.replace('_', "-").as_str()) {
        return Err(format!(
            "unknown secret '{name}'; secrets: {}",
            SECRET_NAMES.join(", ")
        ));
    }
    let p = dir.join(config::SECRETS_FILE);
    let mut s = Secrets::load(&p)?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|e| format!("cannot read the value: {e}"))?;
    s.set(name, &line)?;
    s.save(&p)?;
    Ok(Done::ok(if line.trim().is_empty() {
        format!("{name} removed")
    } else {
        format!("{name} saved in {} (readable only by you)", p.display())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn config_test_and_send_through_a_local_webhook() {
        let t = TempDir::new("alert");
        let d = t.path().to_str().unwrap();
        let run = |a: &[&str]| {
            let mut v = s(a);
            v.extend(s(&["--config", d]));
            run_with(&v, &mut &b""[..])
        };
        assert_eq!(run(&["config", "set", "desktop", "off"]).code, 0);
        let r = run(&["test"]);
        assert_eq!(r.code, 1);
        assert!(r.out.contains("No alert sink is on"));
        assert_eq!(run(&["config", "set", "nope", "1"]).code, 1);
        assert_eq!(run(&["send", "bogus", "x"]).code, 2);
        assert_eq!(run(&["frob"]).code, 2);

        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let mut bodies = Vec::new();
            for _ in 0..2 {
                let (mut c, _) = l.accept().unwrap();
                let mut buf = vec![0u8; 8192];
                let mut got = Vec::new();
                while !String::from_utf8_lossy(&got).contains("}") {
                    let n = c.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
                bodies.push(String::from_utf8_lossy(&got).into_owned());
            }
            bodies
        });
        let url = format!("http://127.0.0.1:{port}/hook");
        assert_eq!(run(&["config", "set", "webhook.url", &url]).code, 0);
        assert_eq!(run(&["config", "set", "webhook.enabled", "on"]).code, 0);
        let mut v = s(&["config", "secret", "webhook-token", "--config", d]);
        let r = run_with(&v, &mut &b"tok-123\n"[..]);
        assert_eq!(r.code, 0, "{}", r.err);
        v.clear();
        let shown = run(&["config", "show"]);
        assert!(shown.out.contains("webhook-token set") && !shown.out.contains("tok-123"));
        let r = run(&["test", "--json"]);
        assert_eq!(r.code, 0, "{} {}", r.out, r.err);
        let v: serde_json::Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["result"]["sent"][0]["sink"], "webhook");
        let r = run(&[
            "send",
            "batch-completed",
            "Batch done",
            "3 discs",
            "--library",
            "/lib",
        ]);
        assert_eq!(r.code, 0, "{} {}", r.out, r.err);
        // disc-archived is off by default: nothing is sent.
        let r = run(&["send", "disc-archived", "x"]);
        assert!(r.out.contains("switched off"));
        let bodies = h.join().unwrap();
        assert!(bodies[0].contains("Authorization: Bearer tok-123"));
        assert!(bodies[1].contains("\"event\":\"batch-completed\""));
        assert!(bodies[1].contains("\"library\":\"/lib\""));
        let r = run(&["storage", d, "--min-gb", "0", "--json"]);
        assert_eq!(r.code, 0);
        assert!(run(&["events"]).out.contains("loader-problem"));
    }
}
