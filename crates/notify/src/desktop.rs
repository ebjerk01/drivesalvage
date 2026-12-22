// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop notifications over the session D-Bus.
//!
//! Provenance: original code after the freedesktop Desktop Notifications
//! Specification 1.2: `org.freedesktop.Notifications.Notify` (signature
//! `susssasa{sv}i`) on `/org/freedesktop/Notifications`, the `urgency`
//! (byte) and `desktop-entry` (string) hints. D-Bus through the zbus crate.

use crate::event::Alert;
use crate::Result;

/// The app's desktop entry (icon and grouping in notification lists).
pub const DESKTOP_ENTRY: &str = "org.drivesalvage.Backup";

/// Shows `alert` as a desktop notification: on the session bus, or on the
/// bus at `address` (tests). Returns the notification id in words. A
/// notification service that does not answer within 15 s is given up on
/// (zbus 4 has no call timeout of its own), so a batch is never held up.
#[cfg(target_os = "linux")]
pub fn send(alert: &Alert, address: Option<&str>) -> Result<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (a, addr) = (alert.clone(), address.map(str::to_owned));
    std::thread::Builder::new()
        .name("ds-notify".into())
        .spawn(move || {
            let _ = tx.send(send_now(&a, addr.as_deref()));
        })
        .map_err(|e| format!("desktop notification: {e}"))?;
    rx.recv_timeout(std::time::Duration::from_secs(15))
        .unwrap_or_else(|_| Err("the desktop notification service did not answer".into()))
}

#[cfg(target_os = "linux")]
fn send_now(alert: &Alert, address: Option<&str>) -> Result<String> {
    use std::collections::HashMap;
    use zbus::zvariant::Value;

    let explain = |e: zbus::Error| match &e {
        zbus::Error::MethodError(name, _, _)
            if name.as_str() == "org.freedesktop.DBus.Error.ServiceUnknown" =>
        {
            "no notification service on the desktop session (is a desktop running?)".to_owned()
        }
        _ => format!("desktop notification failed: {e}"),
    };
    let conn = match address {
        Some(a) => zbus::blocking::connection::Builder::address(a)
            .and_then(|b| b.build())
            .map_err(|e| format!("cannot reach the D-Bus at the given address: {e}"))?,
        None => zbus::blocking::Connection::session()
            .map_err(|e| format!("no desktop session bus: {e}"))?,
    };
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .map_err(explain)?;
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("urgency", Value::U8(alert.event.urgency()));
    hints.insert("desktop-entry", Value::from(DESKTOP_ENTRY));
    let actions: Vec<&str> = Vec::new();
    let id: u32 = proxy
        .call(
            "Notify",
            &(
                "drivesalvage",
                0u32,
                DESKTOP_ENTRY,
                alert.title.as_str(),
                alert.message.as_str(),
                actions,
                hints,
                -1i32,
            ),
        )
        .map_err(explain)?;
    Ok(format!("shown (notification {id})"))
}

#[cfg(not(target_os = "linux"))]
pub fn send(_: &Alert, _: Option<&str>) -> Result<String> {
    Err("desktop notifications are only implemented on Linux".into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::BufRead;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};
    use zbus::zvariant::OwnedValue;

    type Seen = Arc<Mutex<Vec<(String, String, String, u8)>>>;

    /// A stand-in notification server.
    struct Fake {
        seen: Seen,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Fake {
        #[allow(clippy::too_many_arguments)]
        fn notify(
            &self,
            app_name: String,
            _replaces_id: u32,
            _app_icon: String,
            summary: String,
            body: String,
            _actions: Vec<String>,
            hints: HashMap<String, OwnedValue>,
            _expire_timeout: i32,
        ) -> u32 {
            let urgency = hints
                .get("urgency")
                .and_then(|v| u8::try_from(v).ok())
                .unwrap_or(99);
            self.seen
                .lock()
                .unwrap()
                .push((app_name, summary, body, urgency));
            42
        }
    }

    /// A private bus (its own dbus-daemon, no service activation, no
    /// display), killed on drop.
    struct PrivateBus {
        child: std::process::Child,
        dir: std::path::PathBuf,
        address: String,
    }

    impl PrivateBus {
        fn start() -> Option<PrivateBus> {
            let dir = std::env::temp_dir().join(format!("ds-notify-bus-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).ok()?;
            let conf = dir.join("bus.conf");
            std::fs::write(
                &conf,
                format!(
                    "<busconfig><type>session</type><listen>unix:dir={}</listen>\
                     <auth>EXTERNAL</auth><policy context=\"default\">\
                     <allow send_destination=\"*\"/><allow receive_sender=\"*\"/>\
                     <allow own=\"*\"/><allow user=\"*\"/></policy></busconfig>",
                    dir.display()
                ),
            )
            .ok()?;
            let mut child = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", conf.display()))
                .args(["--nofork", "--print-address=1"])
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut line = String::new();
            std::io::BufReader::new(child.stdout.take()?)
                .read_line(&mut line)
                .ok()?;
            Some(PrivateBus {
                child,
                dir,
                address: line.trim().to_owned(),
            })
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn notify_on_a_private_bus() {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("dbus-daemon not available: desktop notification test skipped");
            return;
        };
        let a = Alert::new(crate::Event::StorageLow, "Disk nearly full", "12 GB left");
        // Nobody owns the name yet: a clear error.
        let e = send(&a, Some(&bus.address)).unwrap_err();
        assert!(e.contains("no notification service"), "{e}");
        let seen = Seen::default();
        let _server = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("org.freedesktop.Notifications")
            .unwrap()
            .serve_at(
                "/org/freedesktop/Notifications",
                Fake { seen: seen.clone() },
            )
            .unwrap()
            .build()
            .unwrap();
        let r = send(&a, Some(&bus.address)).unwrap();
        assert_eq!(r, "shown (notification 42)");
        let got = seen.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![(
                "drivesalvage".to_owned(),
                "Disk nearly full".to_owned(),
                "12 GB left".to_owned(),
                2
            )]
        );
    }
}
