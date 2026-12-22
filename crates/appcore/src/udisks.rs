// SPDX-License-Identifier: GPL-3.0-or-later
//! UDisks2 D-Bus block and drive interfaces for volume labels and explicit eject.
//!
//! Provenance: the UDisks2 D-Bus API reference (interfaces
//! org.freedesktop.UDisks2.Block, .Drive and .Filesystem, published by the
//! udisks project), called through the `zbus` crate. Original code.

use std::{collections::HashMap, path::Path};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedObjectPath, Value},
};
const SERVICE: &str = "org.freedesktop.UDisks2";

fn block_path(device: &Path) -> Result<String, String> {
    let name = device
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Invalid drive name")?;
    if !name
        .strip_prefix("sr")
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("Only optical drives are supported".into());
    }
    Ok(format!("/org/freedesktop/UDisks2/block_devices/{name}"))
}

pub fn label(device: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let c = Connection::system()?;
    let path = block_path(device)?;
    let b = Proxy::new(&c, SERVICE, path.as_str(), "org.freedesktop.UDisks2.Block")?;
    Ok(b.get_property("IdLabel")?)
}

/// Unmount the disc's filesystems through udisks, then open the tray: udisks
/// `Drive.Eject` first; when udisks refuses (polkit allows it only for the
/// active local session, so an app started from SSH is refused), the kernel's
/// cdrom eject on the device node, which the user can already open.
/// Returns how the tray was opened.
pub fn eject(device: &Path) -> Result<&'static str, Box<dyn std::error::Error>> {
    match eject_udisks(device) {
        Ok(()) => Ok("udisks"),
        Err(e) => match drivesalvage_transport::linux::eject_tray(device) {
            Ok(()) => Ok("kernel cdrom eject, after udisks refused"),
            Err(k) => Err(format!("udisks: {e}; kernel cdrom eject: {k}").into()),
        },
    }
}

fn eject_udisks(device: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let c = Connection::system()?;
    let path = block_path(device)?;
    let b = Proxy::new(&c, SERVICE, path.as_str(), "org.freedesktop.UDisks2.Block")?;
    let drive: OwnedObjectPath = b.get_property("Drive")?;
    let objects = zbus::blocking::fdo::ObjectManagerProxy::builder(&c)
        .destination(SERVICE)?
        .path("/org/freedesktop/UDisks2")?
        .build()?
        .get_managed_objects()?;
    let options: HashMap<&str, Value<'_>> = HashMap::new();
    for (path, interfaces) in objects {
        if interfaces
            .keys()
            .any(|key| key.as_str() == "org.freedesktop.UDisks2.Filesystem")
            && interfaces
                .keys()
                .any(|key| key.as_str() == "org.freedesktop.UDisks2.Block")
        {
            let block = Proxy::new(&c, SERVICE, path.as_str(), "org.freedesktop.UDisks2.Block")?;
            if block.get_property::<OwnedObjectPath>("Drive")? != drive {
                continue;
            }
            let fs = Proxy::new(
                &c,
                SERVICE,
                path.as_str(),
                "org.freedesktop.UDisks2.Filesystem",
            )?;
            if !fs.get_property::<Vec<Vec<u8>>>("MountPoints")?.is_empty() {
                fs.call::<_, _, ()>("Unmount", &(&options,))?;
            }
        }
    }
    let d = Proxy::new(&c, SERVICE, drive.as_str(), "org.freedesktop.UDisks2.Drive")?;
    d.call::<_, _, ()>("Eject", &(&options,))?;
    Ok(())
}
