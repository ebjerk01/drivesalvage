// SPDX-License-Identifier: GPL-3.0-or-later
//! The Alerts settings as the app shows them: what each row holds, saving a
//! change, and the test alert. No toolkit code here; the settings, secrets
//! and senders are `drivesalvage_notify`.
//!
//! Provenance: original code.

use std::path::{Path, PathBuf};

use drivesalvage_notify::config::{Config, Secrets, Security, CONFIG_FILE, SECRETS_FILE};
use drivesalvage_notify::{Alert, Outcome, Sink, Target};

use crate::Result;

/// Where the alert settings live (`alerts.json`, `alerts-secrets.json`).
/// `DRIVESALVAGE_UI_ALERTS_DIR` moves them (screenshots, tests).
pub fn dir() -> PathBuf {
    std::env::var_os("DRIVESALVAGE_UI_ALERTS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(drivesalvage_notify::config::dir)
}

/// The values of the rows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Form {
    pub desktop: bool,
    pub ntfy: bool,
    pub ntfy_server: String,
    pub ntfy_topic: String,
    pub webhook: bool,
    pub webhook_url: String,
    pub email: bool,
    pub email_server: String,
    pub email_port: u16,
    /// 0 STARTTLS, 1 TLS, 2 none (as [`SECURITY`]).
    pub email_security: u32,
    pub email_username: String,
    pub email_from: String,
    /// Comma-separated.
    pub email_to: String,
    pub smtp_password_set: bool,
    pub ntfy_token_set: bool,
    pub webhook_token_set: bool,
}

/// The e-mail security choices, in row order, with their setting values.
pub const SECURITY: [(&str, &str); 3] = [
    ("STARTTLS (port 587)", "starttls"),
    ("TLS (port 465)", "tls"),
    ("None (local relay only)", "none"),
];

/// Reads the settings; a damaged file is an error (the rows then show the
/// defaults and saving is refused until it is fixed).
pub fn load(dir: &Path) -> Result<Form> {
    let c = Config::load(&dir.join(CONFIG_FILE))?;
    let s = Secrets::load(&dir.join(SECRETS_FILE)).unwrap_or_default();
    let set = s.names_set();
    Ok(Form {
        desktop: c.sink_on(Sink::Desktop),
        ntfy: c.ntfy.enabled,
        ntfy_server: c.ntfy.server.clone(),
        ntfy_topic: c.ntfy.topic.clone(),
        webhook: c.webhook.enabled,
        webhook_url: c.webhook.url.clone(),
        email: c.email.enabled,
        email_server: c.email.server.clone(),
        email_port: c.email.port,
        email_security: match c.email.security {
            Security::Starttls => 0,
            Security::Tls => 1,
            Security::None => 2,
        },
        email_username: c.email.username.clone(),
        email_from: c.email.from.clone(),
        email_to: c.email.to.join(", "),
        smtp_password_set: set.contains(&"smtp-password"),
        ntfy_token_set: set.contains(&"ntfy-token"),
        webhook_token_set: set.contains(&"webhook-token"),
    })
}

/// Saves one setting by its `alert config set` key (`ntfy.enabled`,
/// `email.to`, …). A value that does not check out is refused and nothing
/// is saved; switching a sink on needs its fields filled in first.
pub fn set(dir: &Path, key: &str, value: &str) -> Result<()> {
    let path = dir.join(CONFIG_FILE);
    let mut c = Config::load(&path)?;
    c.set(key, value)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    c.save(&path)
}

/// The setting value of a switch.
pub fn switch(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// Saves a password or token (`smtp-password`, `ntfy-token`,
/// `webhook-token`) into the owner-only secrets file; empty clears it.
pub fn set_secret(dir: &Path, name: &str, value: &str) -> Result<()> {
    let path = dir.join(SECRETS_FILE);
    let mut s = Secrets::load(&path)?;
    s.set(name, value)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    s.save(&path)
}

/// Sends a test alert through every sink that is on; for a worker thread.
pub fn test(dir: &Path) -> Result<Vec<Outcome>> {
    let t = Target::load(dir)?;
    let out = t.send(&Alert::test());
    if out.is_empty() {
        return Err("Every alert sink is off; switch one on first.".into());
    }
    Ok(out)
}

/// The test result as one line per sink, and whether all of them worked.
pub fn test_summary(out: &[Outcome]) -> (bool, String) {
    let ok = out.iter().all(|o| o.ok);
    let text = out
        .iter()
        .map(|o| {
            format!(
                "{}: {}",
                sink_title(o.sink),
                if o.ok { "sent" } else { o.detail.as_str() }
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    (ok, text)
}

pub fn sink_title(s: Sink) -> &'static str {
    match s {
        Sink::Desktop => "Desktop notification",
        Sink::Ntfy => "ntfy",
        Sink::Webhook => "Webhook",
        Sink::Email => "E-mail",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-ui-alerts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn form_round_trip() {
        let d = tmp("form");
        let f = load(&d).unwrap();
        assert!(!f.ntfy && !f.webhook && !f.email);
        assert_eq!(f.email_port, 587);
        assert_eq!(f.email_security, 0);
        // A sink cannot be switched on before its fields are filled in.
        assert!(set(&d, "ntfy.enabled", "on").is_err());
        set(&d, "ntfy.topic", "my-discs").unwrap();
        set(&d, "ntfy.enabled", "on").unwrap();
        set(&d, "email.security", SECURITY[1].1).unwrap();
        set(&d, "email.to", "a@example.org, b@example.org").unwrap();
        set_secret(&d, "smtp-password", "hunter2").unwrap();
        let f = load(&d).unwrap();
        assert!(f.ntfy);
        assert_eq!(f.ntfy_topic, "my-discs");
        assert_eq!(f.email_security, 1);
        assert_eq!(f.email_to, "a@example.org, b@example.org");
        assert!(f.smtp_password_set && !f.ntfy_token_set);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn summaries() {
        let out = vec![
            Outcome {
                sink: Sink::Desktop,
                ok: true,
                detail: String::new(),
            },
            Outcome {
                sink: Sink::Ntfy,
                ok: false,
                detail: "cannot reach ntfy.example".into(),
            },
        ];
        let (ok, text) = test_summary(&out);
        assert!(!ok);
        assert_eq!(
            text,
            "Desktop notification: sent\nntfy: cannot reach ntfy.example"
        );
    }
}
