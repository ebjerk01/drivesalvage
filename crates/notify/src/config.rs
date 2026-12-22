// SPDX-License-Identifier: GPL-3.0-or-later
//! Alert settings (`alerts.json`) and secrets (`alerts-secrets.json`, mode
//! 0600) in the drivesalvage configuration folder.
//!
//! Provenance: original code. The folder follows the XDG Base Directory
//! Specification 0.8 (`$XDG_CONFIG_HOME`, else `~/.config`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Event, Sink};
use crate::Result;

pub const CONFIG_FILE: &str = "alerts.json";
pub const SECRETS_FILE: &str = "alerts-secrets.json";

/// The drivesalvage configuration folder (`$XDG_CONFIG_HOME/drivesalvage`,
/// else `~/.config/drivesalvage`), shared with the desktop app's settings.
pub fn dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("drivesalvage")
}

/// ntfy settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ntfy {
    pub enabled: bool,
    /// The server (`https://ntfy.sh` or your own).
    pub server: String,
    pub topic: String,
}

impl Default for Ntfy {
    fn default() -> Self {
        Ntfy {
            enabled: false,
            server: "https://ntfy.sh".into(),
            topic: String::new(),
        }
    }
}

/// Webhook settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Webhook {
    pub enabled: bool,
    pub url: String,
}

/// How the e-mail connection is secured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Security {
    /// Plain connection, then STARTTLS (port 587); refused if the server
    /// does not offer it.
    #[default]
    Starttls,
    /// TLS from the start (port 465).
    Tls,
    /// No encryption: only for a relay on this computer, and never with a
    /// password.
    None,
}

/// E-mail settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Email {
    pub enabled: bool,
    pub server: String,
    pub port: u16,
    pub security: Security,
    /// Login name; empty for no login. The password is a secret.
    pub username: String,
    pub from: String,
    pub to: Vec<String>,
}

impl Default for Email {
    fn default() -> Self {
        Email {
            enabled: false,
            server: String::new(),
            port: 587,
            security: Security::Starttls,
            username: String::new(),
            from: String::new(),
            to: Vec::new(),
        }
    }
}

/// `alerts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Desktop notifications: `None` (auto) is on when a desktop session
    /// exists.
    pub desktop: Option<bool>,
    pub ntfy: Ntfy,
    pub webhook: Webhook,
    pub email: Email,
    /// Events switched on or off; missing ones use [`Event::default_on`].
    pub events: BTreeMap<Event, bool>,
    /// The free space under which `storage-low` is raised, in GB (10^9
    /// bytes).
    pub storage_min_gb: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            desktop: None,
            ntfy: Ntfy::default(),
            webhook: Webhook::default(),
            email: Email::default(),
            events: BTreeMap::new(),
            storage_min_gb: 20,
        }
    }
}

/// Whether a desktop session is there to show notifications: a session bus
/// and a display.
pub fn desktop_session() -> bool {
    let bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
        || std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| Path::new(&d).join("bus").exists());
    let display =
        std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_some();
    bus && display
}

impl Config {
    /// Loads `path`; a missing file gives the defaults, a damaged one an
    /// error (so a typo is not silently replaced).
    pub fn load(path: &Path) -> Result<Config> {
        match fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Saves atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut s = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        s.push('\n');
        write_private(path, s.as_bytes(), false)
    }

    /// Whether this event raises alerts.
    pub fn wants(&self, e: Event) -> bool {
        e == Event::Test || self.events.get(&e).copied().unwrap_or(e.default_on())
    }

    /// Whether a sink is switched on (desktop: also in auto mode with a
    /// desktop session).
    pub fn sink_on(&self, s: Sink) -> bool {
        match s {
            Sink::Desktop => self.desktop.unwrap_or_else(desktop_session),
            Sink::Ntfy => self.ntfy.enabled,
            Sink::Webhook => self.webhook.enabled,
            Sink::Email => self.email.enabled,
        }
    }

    /// Sets one setting by its dotted key (`ntfy.topic`, `email.to`,
    /// `events.drives-idle`, `desktop`, `storage-min-gb`). Values: `on`/`off`
    /// for switches (`auto` for `desktop`), numbers, text; `email.to` takes
    /// a comma-separated list. The result is checked before it is kept.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let mut v = serde_json::to_value(&*self).map_err(|e| e.to_string())?;
        let key = key.replace('_', "-");
        let parts: Vec<&str> = key.split('.').collect();
        let new = match parts.as_slice() {
            ["desktop"] => match value {
                "auto" => Value::Null,
                _ => Value::Bool(switch(value)?),
            },
            ["storage-min-gb"] => Value::from(number(value)?),
            ["events", e] => {
                if Event::parse(e).is_none() {
                    return Err(format!(
                        "unknown event '{e}'; events: {}",
                        Event::ALL.map(|e| e.name()).join(", ")
                    ));
                }
                Value::Bool(switch(value)?)
            }
            [_, "enabled"] => Value::Bool(switch(value)?),
            ["email", "port"] => Value::from(number(value)?),
            ["email", "to"] => Value::from(
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>(),
            ),
            ["ntfy" | "webhook" | "email", _] => Value::from(value.trim()),
            _ => return Err(format!("unknown setting '{key}' (see `alert config show`)")),
        };
        let field = |p: &str| {
            if p == "storage-min-gb" {
                "storage_min_gb".to_owned()
            } else {
                p.to_owned()
            }
        };
        let slot = match parts.as_slice() {
            [a] => v.get_mut(field(a)),
            [a, b] => v.get_mut(*a).and_then(|o| {
                if *a == "events" {
                    o.as_object_mut()
                        .map(|m| m.entry(b.to_string()).or_insert(Value::Null))
                } else {
                    o.get_mut(*b)
                }
            }),
            _ => None,
        }
        .ok_or_else(|| format!("unknown setting '{key}' (see `alert config show`)"))?;
        *slot = new;
        let c: Config =
            serde_json::from_value(v).map_err(|e| format!("{key}: not a valid value: {e}"))?;
        c.validate()?;
        *self = c;
        Ok(())
    }

    /// Checks what can be checked without sending anything.
    pub fn validate(&self) -> Result<()> {
        if self.ntfy.enabled {
            drivesalvage_net::Url::parse(&self.ntfy.server)
                .map_err(|e| format!("ntfy server: {e}"))?;
            if !valid_topic(&self.ntfy.topic) {
                return Err("ntfy topic: letters, digits, '-' and '_' only (1-64)".into());
            }
        }
        if self.webhook.enabled {
            drivesalvage_net::Url::parse(&self.webhook.url)
                .map_err(|e| format!("webhook URL: {e}"))?;
        }
        if self.email.enabled {
            if self.email.server.is_empty()
                || self.email.from.is_empty()
                || self.email.to.is_empty()
            {
                return Err("e-mail: set email.server, email.from and email.to first".into());
            }
            for a in std::iter::once(&self.email.from).chain(&self.email.to) {
                crate::smtp::check_address(a)?;
            }
            if self.email.security == Security::None && !self.email.username.is_empty() {
                return Err(
                    "e-mail: a login needs an encrypted connection (security starttls or tls)"
                        .into(),
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn valid_topic(t: &str) -> bool {
    (1..=64).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn switch(v: &str) -> Result<bool> {
    match v {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(format!("'{v}': expected on or off")),
    }
}

fn number(v: &str) -> Result<u64> {
    v.trim()
        .parse()
        .map_err(|_| format!("'{v}': expected a whole number"))
}

/// Passwords and tokens, kept apart from the settings in a file only the
/// owner can read. `Debug` shows which are set, never their values.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Secrets {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smtp_password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ntfy_token: Option<String>,
    /// Sent as `Authorization: Bearer` to the webhook.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_token: Option<String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |o: &Option<String>| if o.is_some() { "set" } else { "not set" };
        f.debug_struct("Secrets")
            .field("smtp_password", &set(&self.smtp_password))
            .field("ntfy_token", &set(&self.ntfy_token))
            .field("webhook_token", &set(&self.webhook_token))
            .finish()
    }
}

/// The secret names `alert config secret` takes.
pub const SECRET_NAMES: [&str; 3] = ["smtp-password", "ntfy-token", "webhook-token"];

impl Secrets {
    /// Loads `path` (missing: none set). A file others can read is refused
    /// until its permissions are fixed.
    pub fn load(path: &Path) -> Result<Secrets> {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Secrets::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(format!(
                    "{} can be read by other users; run `chmod 600 {}` (the alert secrets \
                     are not used until then)",
                    path.display(),
                    path.display()
                ));
            }
        }
        let _ = meta;
        let b = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        // The parse error would quote the file: say only where it is.
        serde_json::from_slice(&b).map_err(|e| {
            format!(
                "{}: not valid JSON (line {}, column {})",
                path.display(),
                e.line(),
                e.column()
            )
        })
    }

    /// Saves with mode 0600.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut s = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        s.push('\n');
        write_private(path, s.as_bytes(), true)
    }

    /// Sets (or with an empty value, clears) a secret by name.
    pub fn set(&mut self, name: &str, value: &str) -> Result<()> {
        let slot = match name.replace('_', "-").as_str() {
            "smtp-password" => &mut self.smtp_password,
            "ntfy-token" => &mut self.ntfy_token,
            "webhook-token" => &mut self.webhook_token,
            _ => {
                return Err(format!(
                    "unknown secret '{name}'; secrets: {}",
                    SECRET_NAMES.join(", ")
                ))
            }
        };
        let v = value.trim_end_matches(['\r', '\n']);
        if v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(format!("{name}: one line only"));
        }
        *slot = (!v.is_empty()).then(|| v.to_owned());
        Ok(())
    }

    /// Which secrets are set (names only).
    pub fn names_set(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.smtp_password.is_some() {
            v.push("smtp-password");
        }
        if self.ntfy_token.is_some() {
            v.push("ntfy-token");
        }
        if self.webhook_token.is_some() {
            v.push("webhook-token");
        }
        v
    }
}

/// Writes a file atomically (temporary file, then rename); `private` makes
/// it 0600 from the start.
fn write_private(path: &Path, data: &[u8], private: bool) -> Result<()> {
    let dir = path.parent().ok_or("no parent folder")?;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(if private { 0o600 } else { 0o644 });
    }
    let _ = private;
    let r = o.open(&tmp).and_then(|mut f| {
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(data)?;
        f.sync_all()
    });
    if let Err(e) = r {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-notify-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn defaults_and_set() {
        let mut c = Config::default();
        assert!(!c.sink_on(Sink::Ntfy) && !c.sink_on(Sink::Webhook) && !c.sink_on(Sink::Email));
        assert!(!c.wants(Event::DiscArchived) && c.wants(Event::DiscAttention));
        c.set("ntfy.topic", "disc-room_1").unwrap();
        c.set("ntfy.enabled", "on").unwrap();
        assert!(c.sink_on(Sink::Ntfy));
        assert!(c.set("ntfy.topic", "bad topic").is_err());
        assert_eq!(
            c.ntfy.topic, "disc-room_1",
            "a refused value leaves the old one"
        );
        c.set("events.disc-archived", "on").unwrap();
        assert!(c.wants(Event::DiscArchived));
        assert!(c.set("events.nope", "on").is_err());
        c.set("desktop", "off").unwrap();
        assert!(!c.sink_on(Sink::Desktop));
        c.set("desktop", "auto").unwrap();
        assert_eq!(c.desktop, None);
        c.set("storage-min-gb", "50").unwrap();
        assert_eq!(c.storage_min_gb, 50);
        assert!(
            c.set("email.enabled", "on").is_err(),
            "needs server, from, to"
        );
        c.set("email.server", "smtp.example.org").unwrap();
        c.set("email.from", "discs@example.org").unwrap();
        c.set("email.to", "a@example.org, b@example.org").unwrap();
        c.set("email.port", "465").unwrap();
        c.set("email.security", "tls").unwrap();
        c.set("email.enabled", "on").unwrap();
        assert_eq!(c.email.to.len(), 2);
        assert!(c.set("email.security", "rot13").is_err());
        c.set("email.username", "me").unwrap();
        assert!(c.set("email.security", "none").is_err());
        assert!(c.set("nope", "1").is_err());
        assert!(
            c.set("webhook.url", "ftp://x").is_ok(),
            "checked when switched on"
        );
        assert!(c.set("webhook.enabled", "on").is_err());
        let d = tmp("cfg");
        let p = d.join(CONFIG_FILE);
        c.save(&p).unwrap();
        assert_eq!(Config::load(&p).unwrap(), c);
        assert_eq!(
            Config::load(&d.join("none.json")).unwrap(),
            Config::default()
        );
        fs::write(&p, "{oops").unwrap();
        assert!(Config::load(&p).is_err());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn secrets_are_private_and_never_shown() {
        let d = tmp("sec");
        let p = d.join(SECRETS_FILE);
        let mut s = Secrets::default();
        s.set("smtp-password", "hunter2\n").unwrap();
        s.set("ntfy_token", "tk_abc").unwrap();
        assert!(s.set("nope", "x").is_err());
        assert!(s.set("ntfy-token", "a\nb").is_err());
        s.save(&p).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let l = Secrets::load(&p).unwrap();
            assert_eq!(l, s);
            assert_eq!(l.smtp_password.as_deref(), Some("hunter2"));
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
            let e = Secrets::load(&p).unwrap_err();
            assert!(e.contains("chmod 600") && !e.contains("hunter2"));
            fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(&p, "{\"smtp_password\": hunter2}").unwrap();
            let e = Secrets::load(&p).unwrap_err();
            assert!(!e.contains("hunter2"), "{e}");
        }
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("hunter2") && !dbg.contains("tk_abc"), "{dbg}");
        assert_eq!(s.names_set(), vec!["smtp-password", "ntfy-token"]);
        s.set("smtp-password", "").unwrap();
        assert_eq!(s.smtp_password, None);
        fs::remove_dir_all(d).unwrap();
    }
}
