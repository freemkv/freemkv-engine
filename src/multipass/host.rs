//! The reader side of a recovery: the front end's host, and telling a drive fault from others.

#[cfg(doc)]
use super::MultipassOpts;

/// What a front end does around the passes of a recovery: it owns the reader the passes
/// read, and may bring a lost transport back or un-wedge the drive before a patch pass.
/// The recovery's policy is data ([`MultipassOpts`]); [`ReaderHost`] is the host over a
/// plain reader.
pub trait PassHost {
    /// The sector source every pass reads. A host that recovers a lost transport may
    /// return a different (re-opened) drive afterwards.
    fn reader(&mut self) -> &mut dyn libfreemkv::SectorSource;

    /// Sweep attempt `attempt` failed on a transport fault `e` (a bridge crash): bring the
    /// drive back and return `true` to sweep again, resuming what the failed attempt wrote,
    /// while [`MultipassOpts::max_sweep_attempts`] allows. Default: `false`, the run fails
    /// with `e`.
    fn recover_transport(&mut self, _attempt: u32, _e: &libfreemkv::Error) -> bool {
        false
    }

    /// Patch pass `pass` (2 = the first patch pass) is about to read: the moment to
    /// un-wedge the drive. Default: nothing.
    fn before_patch(&mut self, _pass: u32) {}
}

/// A [`PassHost`] over a plain reader: one sweep attempt, nothing between passes.
pub struct ReaderHost<'a>(pub &'a mut dyn libfreemkv::SectorSource);

impl PassHost for ReaderHost<'_> {
    fn reader(&mut self) -> &mut dyn libfreemkv::SectorSource {
        &mut *self.0
    }
}

// A pass's reader that notes whether its last read failed with an OS error: the image and the
// mapfile fail with `IoError` too, and only this tells the drive's apart.
pub(super) struct DriveReads<'a> {
    pub(super) inner: &'a mut dyn libfreemkv::SectorSource,
    pub(super) io_failed: bool,
}

impl DriveReads<'_> {
    fn noted(&mut self, r: crate::Result<usize>) -> crate::Result<usize> {
        self.io_failed = matches!(r, Err(libfreemkv::Error::IoError { .. }));
        r
    }
}

impl libfreemkv::SectorSource for DriveReads<'_> {
    fn capacity_sectors(&self) -> u32 {
        self.inner.capacity_sectors()
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> crate::Result<usize> {
        let r = self.inner.read_sectors(lba, count, buf, recovery);
        self.noted(r)
    }
    fn read_sectors_fua(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
        fua: bool,
    ) -> crate::Result<usize> {
        let r = self.inner.read_sectors_fua(lba, count, buf, recovery, fua);
        self.noted(r)
    }
    fn set_speed(&mut self, kbs: u16) {
        self.inner.set_speed(kbs)
    }
    fn set_unit_base(&mut self, lba: u32) {
        self.inner.set_unit_base(lba)
    }
    fn unmapped_stream_files(&self) -> &[libfreemkv::sector::bus_removal::UnmappedStreamFile] {
        self.inner.unmapped_stream_files()
    }
    fn random_access(&self) -> bool {
        self.inner.random_access()
    }
}

// Whether `e` is a transport fault of the drive. `io_failed`: its last read failed with an OS
// error; otherwise an `IoError` is the image's or the mapfile's.
pub(super) fn is_drive_fault(e: &libfreemkv::Error, io_failed: bool) -> bool {
    e.is_scsi_transport_failure() && (io_failed || !matches!(e, libfreemkv::Error::IoError { .. }))
}

// Whether `e` says the output stopped taking data: its mapfile is not read or written again.
pub(crate) fn output_hung(e: &libfreemkv::Error) -> bool {
    use libfreemkv::Error as E;
    matches!(
        e,
        E::PipelineJoinTimeout | E::SyncTimeout | E::TimedOut { .. }
    )
}
