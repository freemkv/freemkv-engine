//! The front ends' one door to a drive device. Work that reads a disc (a rip, a copy, a
//! title mux) goes through [`crate::run()`]; what is left for a front end is the device
//! itself: open it to eject, to show what it is, to probe it before a scan, or to bring it
//! back after a transport fault.

use std::path::Path;

/// Open the drive at `path` (no bring-up, no scan).
pub fn open(path: &Path) -> crate::Result<libfreemkv::Drive> {
    let drive = libfreemkv::Drive::open(path)?;
    Ok(drive)
}

/// Open and bring up the drive `target` as a session under `spec`'s credentials, ready to
/// scan (no scan yet).
pub fn open_session(
    target: libfreemkv::DeviceTarget,
    spec: libfreemkv::KeySpec,
) -> crate::Result<libfreemkv::DiscSession> {
    libfreemkv::DiscSession::open(target, spec)
}

/// [`open_session`] under the caller's Stop token: a Stop ends the bring-up, and the drive
/// checks `halt` on every command from then on.
pub fn open_session_with(
    target: libfreemkv::DeviceTarget,
    spec: libfreemkv::KeySpec,
    halt: &libfreemkv::Halt,
) -> crate::Result<libfreemkv::DiscSession> {
    libfreemkv::DiscSession::open_with(target, spec, halt)
}
