//! The drive of the crate `drive`, and what this crate adds to it: it is read like a disc image.
//!
//! A front end comes here for the device itself: open it to eject, to show what it is, to probe
//! it before a scan, or to bring it back after a transport fault. Work that reads a disc (a rip,
//! a copy, a title mux) goes through [`crate::run()`].

use crate::error::{Error, Result};
use crate::sector::SectorSource;
use crate::sector::bus_removal::UnmappedStreamFile;
use crate::session::{DeviceTarget, DiscSession, KeySpec};
use std::path::Path;

pub use ::drive::{Drive, DriveStatus, find_drive};

/// Open the drive at `path` (no bring-up, no scan).
pub fn open(path: &Path) -> Result<Drive> {
    Ok(Drive::open(path)?)
}

/// Open and bring up the drive `target` as a session under `spec`'s credentials, ready to
/// scan (no scan yet).
pub fn open_session(target: DeviceTarget, spec: KeySpec) -> Result<DiscSession> {
    DiscSession::open(target, spec)
}

/// [`open_session`] under the caller's Stop token: a Stop ends the bring-up, and the drive
/// checks `halt` on every command from then on.
pub fn open_session_with(
    target: DeviceTarget,
    spec: KeySpec,
    halt: &crate::Halt,
) -> Result<DiscSession> {
    DiscSession::open_with(target, spec, halt)
}

/// The SCSI status and sense behind `e`. Status 0 means the error carries no SCSI context; an
/// I/O error or a missing device counts as a transport failure (`FFh`), never as a bad sector.
pub fn extract_scsi_context(e: &Error) -> (u8, Option<crate::scsi::ScsiSense>) {
    (e.scsi_status().unwrap_or(0), e.scsi_sense().copied())
}

// `capacity_sectors` stays at its default 0: key acquisition tells a drive from an image file
// by it (`keys::evidence::fatal_read_of`), so a dead bus is never taken for an unreadable unit.
impl SectorSource for Drive {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> Result<usize> {
        Ok(Drive::read_sectors(self, lba, count, buf, recovery)?)
    }

    fn read_sectors_fua(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
        fua: bool,
    ) -> Result<usize> {
        Ok(Drive::read_sectors_fua(
            self, lba, count, buf, recovery, fua,
        )?)
    }

    fn set_speed(&mut self, kbs: u16) {
        Drive::set_speed(self, kbs);
    }

    fn unmapped_stream_files(&self) -> &[UnmappedStreamFile] {
        Drive::unmapped_stream_files(self)
    }
}

/// What a drive of a test fails with, for an error that a disc image of this crate gave.
#[cfg(test)]
pub(crate) fn drive_error(e: Error) -> ::drive::Error {
    match e {
        Error::ScsiError {
            opcode,
            status,
            sense,
        } => ::drive::Error::ScsiError {
            opcode,
            status,
            sense,
        },
        Error::DiscRead {
            sector,
            status,
            sense,
        } => ::drive::Error::DiscRead {
            sector,
            status,
            sense,
        },
        Error::Halted => ::drive::Error::Halted,
        e => std::io::Error::from(e).into(),
    }
}

#[cfg(test)]
#[path = "drive_tests.rs"]
mod tests;
