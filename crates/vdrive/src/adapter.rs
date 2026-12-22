// SPDX-License-Identifier: GPL-3.0-or-later
//! In-process transport: the virtual drive behind the transport crate's mock, so
//! the optical identify, read and merge code runs against it unchanged. Commands
//! still pass the MMC allow-list on the way in.
//!
//! Provenance: original glue over `drivesalvage-transport`'s `MmcDevice`.

use std::cell::{Ref, RefCell, RefMut};
use std::rc::Rc;

use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};

use crate::drive::VirtualDrive;

impl MmcDevice for VirtualDrive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.command(cdb, buf).into()
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.command_out(cdb, data).into()
    }
}

/// A drive shared between a transport and its owner, who can change the medium or
/// press the eject button while the transport is in use.
#[derive(Debug, Clone)]
pub struct SharedDrive(Rc<RefCell<VirtualDrive>>);

impl SharedDrive {
    pub fn new(drive: VirtualDrive) -> SharedDrive {
        SharedDrive(Rc::new(RefCell::new(drive)))
    }

    /// The drive. Panics if a command is executing (it never is between calls).
    pub fn get(&self) -> Ref<'_, VirtualDrive> {
        self.0.borrow()
    }

    /// The drive, mutably.
    pub fn get_mut(&self) -> RefMut<'_, VirtualDrive> {
        self.0.borrow_mut()
    }
}

impl MmcDevice for SharedDrive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.0.borrow_mut().command(cdb, buf).into()
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.0.borrow_mut().command_out(cdb, data).into()
    }
}

/// A transport whose MMC commands the drive executes.
pub fn in_process(drive: VirtualDrive) -> MockTransport {
    MockTransport::new().with_mmc(drive)
}

/// A transport over a shared drive.
pub fn in_process_shared(drive: &SharedDrive) -> MockTransport {
    MockTransport::new().with_mmc(drive.clone())
}
