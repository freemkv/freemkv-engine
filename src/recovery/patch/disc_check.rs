//! Whether the disc in the drive is the image's: the image's volume descriptors and their
//! comparison with the disc's.

use std::io::SeekFrom;

use libfreemkv::error::{Error, Result};
use libfreemkv::sector::SectorSource;

use super::super::mapfile::{self, Mapfile, SectorStatus};
use super::super::section_recover::{AfterChange, SECTOR, disc_after_change, pause_not_ready};
use super::recovery_read;
use crate::engine_halt::EngineHalt;

/// Where a disc says which one it is: the ISO 9660 and UDF volume descriptors.
pub(in crate::recovery) const WITNESS_LBA: u32 = 16;
pub(in crate::recovery) const WITNESS_SECTORS: u64 = 32;

#[cfg(test)]
thread_local! {
    // How many of this thread's next reads of an image's descriptors fail.
    pub(super) static FAIL_WITNESS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// The image's sectors from [`WITNESS_LBA`] on, as far as the map calls them read.
pub(in crate::recovery) struct DiscWitness {
    image: Vec<u8>,
    // (first sector, sectors) of each held run, counted from WITNESS_LBA.
    held: Vec<(usize, usize)>,
    // The image holds descriptors that could not be read: no disc can be shown to be its own.
    unread: bool,
}

impl DiscWitness {
    pub(super) fn unread() -> Self {
        Self {
            image: Vec::new(),
            held: Vec::new(),
            unread: true,
        }
    }

    pub(in crate::recovery) fn is_unread(&self) -> bool {
        self.unread
    }

    // `None`: no whole sector was read, there is no such image, or those sectors are blank.
    // `Err`: they could not be read.
    pub(in crate::recovery) fn of_image(
        path: &std::path::Path,
        map: &Mapfile,
    ) -> std::io::Result<Option<Self>> {
        Self::read(path, map).inspect_err(|e| {
            tracing::warn!(target: "freemkv::scan", error = %e, "the image's volume descriptors could not be read; the disc in the drive is not checked against it");
        })
    }

    fn read(path: &std::path::Path, map: &Mapfile) -> std::io::Result<Option<Self>> {
        use std::io::{ErrorKind, Read as _, Seek as _};
        #[cfg(test)]
        {
            let left = FAIL_WITNESS.get();
            if left > 0 {
                FAIL_WITNESS.set(left - 1);
                return Err(std::io::Error::other("witness"));
            }
        }
        let base = WITNESS_LBA as u64 * SECTOR;
        let want = (base, WITNESS_SECTORS * SECTOR);
        let mut image = vec![0u8; want.1 as usize];
        let mut held = Vec::new();
        let mut f = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let read = map.ranges_with(&[SectorStatus::Finished]);
        for (pos, len) in mapfile::intersect(&[want], &read) {
            let first = (pos - base).div_ceil(SECTOR) as usize;
            let end = ((pos + len - base) / SECTOR) as usize;
            if first >= end {
                continue;
            }
            f.seek(SeekFrom::Start(base + first as u64 * SECTOR))?;
            let run = first * SECTOR as usize..end * SECTOR as usize;
            match f.read_exact(&mut image[run]) {
                Ok(()) => {}
                // A cut image.
                Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
                Err(e) => return Err(e),
            }
            held.push((first, end - first));
        }
        // Sectors not held stay zero, so this asks about the held ones only.
        let found = image.iter().any(|&b| b != 0);
        Ok(found.then_some(Self {
            image,
            held,
            unread: false,
        }))
    }

    // Reads each held run into its place; a dead sector between two runs is not read.
    fn read_runs<R: SectorSource + ?Sized>(
        &self,
        reader: &mut R,
        recovery: bool,
    ) -> Result<Vec<u8>> {
        let mut got = vec![0u8; self.image.len()];
        for &(first, n) in &self.held {
            let run = first * SECTOR as usize..(first + n) * SECTOR as usize;
            let lba = WITNESS_LBA + first as u32;
            recovery_read(reader, lba, n as u16, &mut got[run], recovery, false)?;
        }
        Ok(got)
    }

    // Whether the disc holds exactly the image's held sectors.
    pub(in crate::recovery) fn is_on_disc<R: SectorSource + ?Sized>(
        &self,
        reader: &mut R,
        recovery: bool,
    ) -> Result<bool> {
        Ok(self.read_runs(reader, recovery)? == self.image)
    }

    // (LBA, sector) over the image's copy of the witness area.
    fn sectors(&self) -> impl Iterator<Item = (u32, &[u8])> {
        (WITNESS_LBA..).zip(self.image.chunks(SECTOR as usize))
    }

    // Whether a descriptor that names the volume is held in the image and differs on the disc.
    // Read one by one: a sector that does not read proves nothing and hides no other.
    // `None`: another disc.
    fn is_another_disc<R: SectorSource + ?Sized>(
        &self,
        reader: &mut R,
    ) -> Result<Option<DiscCheck>> {
        let (mut same, mut open) = (false, false);
        let mut got = [0u8; SECTOR as usize];
        for (lba, held) in self.sectors().filter(|&(lba, s)| names_volume(lba, s)) {
            match recovery_read(reader, lba, 1, &mut got, false, false) {
                Ok(_) if *held == got => same = true,
                Ok(_) if names_volume(lba, &got) => return Ok(None),
                Err(e)
                    if e.is_scsi_transport_failure()
                        || matches!(e, Error::Halted)
                        || e.scsi_sense().is_some_and(|s| s.is_unit_attention()) =>
                {
                    return Err(e);
                }
                _ => open = true,
            }
        }
        Ok(Some(match (same, open) {
            (true, _) => DiscCheck::Same,
            (false, true) => DiscCheck::Open,
            (false, false) => DiscCheck::Nothing,
        }))
    }
}

// An ISO 9660 primary or supplementary volume descriptor (ECMA-119 8.1.1: types 1 and 2; a boot
// record or the set terminator names no volume), or a UDF Primary Volume Descriptor (ECMA-167
// 3/10.1: tag 1 with its own checksum and location, 3/7.2).
pub(super) fn names_volume(lba: u32, s: &[u8]) -> bool {
    let sum = s[..16]
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 4)
        .fold(0u8, |a, (_, &b)| a.wrapping_add(b));
    (matches!(s[0], 1 | 2) && s[1..6] == *b"CD001")
        || (s[..2] == [1, 0] && s[4] == sum && s[12..16] == lba.to_le_bytes())
}

// What comparing the drive's disc with the image showed. Another disc is an error (E6011).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::recovery) enum DiscCheck {
    // A descriptor that names the volume is the same on both.
    Same,
    // The image holds none to compare.
    Nothing,
    // No answer, or a Stop.
    Open,
}

// Refuses to add to an image the sectors of a disc proven another than the image's (E6011).
// A 06/28 is told only once, so it is settled here; a sweep that reads ends on any UNIT
// ATTENTION.
pub(in crate::recovery) fn refuse_another_disc<R: SectorSource + ?Sized>(
    path: &std::path::Path,
    map: &Mapfile,
    reader: &mut R,
    halt: &EngineHalt<'_>,
    in_sweep: bool,
) -> Result<DiscCheck> {
    if halt.is_cancelled() {
        return Ok(DiscCheck::Open);
    }
    let witness = match DiscWitness::of_image(path, map) {
        Ok(Some(w)) => w,
        Ok(None) => return Ok(DiscCheck::Nothing),
        Err(_) => return Ok(DiscCheck::Open),
    };
    let mut resets = 0;
    let found = loop {
        let found = witness.is_another_disc(reader);
        if halt.is_cancelled() {
            return Ok(DiscCheck::Open);
        }
        match found {
            // A reset is told once and says nothing of the disc: ask again.
            Err(e)
                if !in_sweep
                    && resets < 4
                    && e.scsi_sense().is_some_and(|s| s.is_unit_attention())
                    && !super::super::read_error::medium_changed(&e) =>
            {
                resets += 1;
            }
            found => break found,
        }
    };
    let e = match found {
        Ok(Some(check)) => return Ok(check),
        Ok(None) => {
            tracing::warn!(target: "freemkv::scan", "refusing: the disc's volume descriptors are not the image's");
            return Err(Error::MapfileInvalid {
                kind: "disc-mismatch",
            });
        }
        Err(e) if in_sweep && e.scsi_sense().is_some_and(|s| s.is_unit_attention()) => {
            return Err(super::super::classify_pass_abort(e, WITNESS_LBA));
        }
        Err(e) if super::super::read_error::medium_changed(&e) => e,
        Err(_) => return Ok(DiscCheck::Open),
    };
    let mut stop = || halt.is_cancelled();
    let mut change = disc_after_change(reader, Some(&witness), &mut stop);
    if matches!(change, AfterChange::DeadBus(_)) {
        // A timeout looks like a dead bus, and a disc spinning up gives one: ask once more.
        pause_not_ready(&mut stop);
        change = disc_after_change(reader, Some(&witness), &mut stop);
    }
    match change {
        AfterChange::OtherDisc => Err(super::super::classify_pass_abort(e, WITNESS_LBA)),
        // A Stop is answered as the same disc.
        AfterChange::SameDisc if halt.is_cancelled() => Ok(DiscCheck::Open),
        // It compared every held sector.
        AfterChange::SameDisc => Ok(DiscCheck::Same),
        AfterChange::DeadBus(_) if halt.is_cancelled() => Ok(DiscCheck::Open),
        // The 06/28 is told only once: the disc may be another one.
        AfterChange::DeadBus(bus) => Err(bus),
    }
}
