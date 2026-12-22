// SPDX-License-Identifier: GPL-3.0-or-later
//! A simulated loader: an input stack, drives, output and reject bins, and
//! faults to inject (a jam on the Nth load, a full output bin). Its state
//! can be saved to a file so separate `loader` commands see the same robot.
//!
//! Provenance: original code.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Drive, DriveState, Error, Info, Loader, Result, State, Status};

/// Faults to inject.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Faults {
    /// Jam on this load (1-based count of loads).
    pub jam_on_load: Option<u32>,
    /// The output bin holds this many discs.
    pub output_capacity: Option<u32>,
}

/// The simulated robot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimLoader {
    /// Disc numbers waiting, top first.
    pub input: Vec<u32>,
    /// The disc in each drive.
    pub drives: Vec<Option<u32>>,
    pub output: Vec<u32>,
    pub rejected: Vec<u32>,
    pub reject_bin: bool,
    pub paused: bool,
    pub error: Option<String>,
    pub loads: u32,
    pub homed: bool,
    pub faults: Faults,
    /// Where the state is saved after each operation.
    #[serde(skip)]
    pub state_file: Option<PathBuf>,
}

impl SimLoader {
    pub fn new(drives: u32, discs: u32) -> SimLoader {
        SimLoader {
            input: (1..=discs).collect(),
            drives: vec![None; drives as usize],
            output: Vec::new(),
            rejected: Vec::new(),
            reject_bin: true,
            paused: false,
            error: None,
            loads: 0,
            homed: false,
            faults: Faults::default(),
            state_file: None,
        }
    }

    /// Loads the state from `path`, or makes a new robot there.
    pub fn with_state(
        path: &Path,
        drives: u32,
        discs: u32,
    ) -> std::result::Result<SimLoader, String> {
        let mut s = match std::fs::read(path) {
            Ok(b) => serde_json::from_slice::<SimLoader>(&b)
                .map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SimLoader::new(drives, discs),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        if s.drives.is_empty() || s.drives.len() > 64 {
            return Err(format!("{}: bad simulated loader state", path.display()));
        }
        s.state_file = Some(path.to_owned());
        s.save();
        Ok(s)
    }

    fn save(&self) {
        if let Some(p) = &self.state_file {
            if let Ok(t) = serde_json::to_vec_pretty(self) {
                let _ = std::fs::write(p, t);
            }
        }
    }

    fn slot(&mut self, drive: u32) -> Result<&mut Option<u32>> {
        let n = self.drives.len();
        self.drives
            .get_mut(drive as usize)
            .ok_or_else(|| Error::NotFound(format!("drive {drive} (this loader has {n})")))
    }

    fn ready(&self) -> Result<()> {
        if let Some(e) = &self.error {
            return Err(Error::Busy(format!(
                "in an error state ({e}); recover first"
            )));
        }
        if self.paused {
            return Err(Error::Busy("paused".into()));
        }
        Ok(())
    }

    fn out(&mut self, drive: u32, reject: bool) -> Result<()> {
        if let Some(e) = &self.error {
            return Err(Error::Busy(format!(
                "in an error state ({e}); recover first"
            )));
        }
        if reject && !self.reject_bin {
            return Err(Error::Unsupported("no reject bin".into()));
        }
        if !reject
            && self
                .faults
                .output_capacity
                .is_some_and(|c| self.output.len() as u32 >= c)
        {
            return Err(Error::OutputFull);
        }
        let disc = self
            .slot(drive)?
            .take()
            .ok_or_else(|| Error::NoDisc(format!("drive {drive} is empty")))?;
        if reject {
            self.rejected.push(disc);
        } else {
            self.output.push(disc);
        }
        Ok(())
    }

    fn done<T>(&self, r: Result<T>) -> Result<T> {
        self.save();
        r
    }
}

impl Loader for SimLoader {
    fn info(&mut self) -> Result<Info> {
        Ok(Info {
            name: "Simulated loader".into(),
            model: "drivesalvage simulator".into(),
            drives: (0..self.drives.len() as u32)
                .map(|i| Drive {
                    index: i,
                    device: None,
                    name: format!("Simulated drive {i}"),
                })
                .collect(),
            capabilities: ["home", "reject", "pause", "recover", "abort"]
                .into_iter()
                .filter(|c| *c != "reject" || self.reject_bin)
                .map(String::from)
                .collect(),
        })
    }

    fn home(&mut self) -> Result<()> {
        self.homed = true;
        self.done(Ok(()))
    }

    fn load(&mut self, drive: u32) -> Result<()> {
        let r = (|| {
            self.ready()?;
            if self.slot(drive)?.is_some() {
                return Err(Error::Busy(format!("drive {drive} already holds a disc")));
            }
            if self.input.is_empty() {
                return Err(Error::InputEmpty);
            }
            self.loads += 1;
            if self.faults.jam_on_load == Some(self.loads) {
                self.error = Some("picker jammed".into());
                return Err(Error::Jam("picker jammed while lifting a disc".into()));
            }
            let disc = self.input.remove(0);
            *self.slot(drive)? = Some(disc);
            Ok(())
        })();
        self.done(r)
    }

    fn unload(&mut self, drive: u32) -> Result<()> {
        let r = self.out(drive, false);
        self.done(r)
    }

    fn reject(&mut self, drive: u32) -> Result<()> {
        let r = self.out(drive, true);
        self.done(r)
    }

    fn status(&mut self) -> Result<Status> {
        Ok(Status {
            state: if self.error.is_some() {
                State::Error
            } else if self.paused {
                State::Paused
            } else {
                State::Ready
            },
            input: Some(self.input.len() as u32),
            output: Some(self.output.len() as u32),
            reject: self.reject_bin.then_some(self.rejected.len() as u32),
            drives: self
                .drives
                .iter()
                .enumerate()
                .map(|(i, d)| DriveState {
                    index: i as u32,
                    disc: Some(d.is_some()),
                })
                .collect(),
            message: self.error.clone(),
        })
    }

    fn pause(&mut self) -> Result<()> {
        self.paused = true;
        self.done(Ok(()))
    }

    fn resume(&mut self) -> Result<()> {
        self.paused = false;
        self.done(Ok(()))
    }

    fn recover(&mut self) -> Result<()> {
        self.error = None;
        self.faults.jam_on_load = None;
        self.done(Ok(()))
    }

    fn abort(&mut self) -> Result<()> {
        self.paused = true;
        self.done(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_file_persists() {
        let p = std::env::temp_dir().join(format!("ds-loader-sim-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let mut a = SimLoader::with_state(&p, 2, 3).unwrap();
        a.load(1).unwrap();
        let mut b = SimLoader::with_state(&p, 9, 9).unwrap();
        let s = b.status().unwrap();
        assert_eq!(s.input, Some(2));
        assert_eq!(s.drives[1].disc, Some(true));
        assert!(matches!(b.load(1), Err(Error::Busy(_))));
        assert!(matches!(b.unload(0), Err(Error::NoDisc(_))));
        assert!(matches!(b.load(5), Err(Error::NotFound(_))));
        b.unload(1).unwrap();
        b.pause().unwrap();
        assert!(matches!(b.load(0), Err(Error::Busy(_))));
        b.resume().unwrap();
        std::fs::write(&p, "{bad").unwrap();
        assert!(SimLoader::with_state(&p, 1, 1).is_err());
        std::fs::remove_file(&p).unwrap();
        let mut c = SimLoader::new(1, 5);
        c.faults.output_capacity = Some(1);
        c.load(0).unwrap();
        c.unload(0).unwrap();
        c.load(0).unwrap();
        assert_eq!(c.unload(0), Err(Error::OutputFull));
    }
}
