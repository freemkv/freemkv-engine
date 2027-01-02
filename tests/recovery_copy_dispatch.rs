//! The public `copy` / `sweep` / `patch` verbs end-to-end against a synthetic `SectorSource`: the
//! copy-dispatch tree, the resume/mapfile reconciliation matrix, the pre-flight decrypt gate, and
//! the Pass-1 damage-jump bookkeeping.

#[path = "common/disc.rs"]
mod disc;
#[path = "common/fn_reader.rs"]
mod fn_reader;

use disc::blank_disc;
use fn_reader::fn_reader;
use freemkv_engine::SectorStatus::{Finished, NonTried, NonTrimmed, Unreadable};
use freemkv_engine::test_api::{
    CopyOptions, PatchOptions, SweepOptions, copy, patch, patch_with, sweep, sweep_with,
};
use freemkv_engine::test_util::aacs_state;
use freemkv_engine::{ContentFormat, Disc, DiscFormat, Error, Halt, SectorSource};
use freemkv_engine::{CopyResult, Mapfile, SectorStatus};
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// What a pass asked of the drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriveEvent {
    /// A read, and the `recovery` (in-drive retry) flag it carried.
    Read {
        lba: u32,
        count: u16,
        ok: bool,
        recovery: bool,
    },
    /// A `SET CD SPEED`.
    Speed(u16),
}

// A drive whose sectors each hold `lba_byte`. A read over a sector of `bad` fails whole.
struct MockReader {
    sectors: u32,
    bad: HashSet<u32>,
    /// A token to cancel once this many reads were asked for.
    halt_after: Option<(usize, Halt)>,
    events: Vec<DriveEvent>,
}

impl MockReader {
    fn clean(sectors: u32) -> Self {
        Self::with_bad(sectors, [])
    }

    fn with_bad(sectors: u32, bad: impl IntoIterator<Item = u32>) -> Self {
        MockReader {
            sectors,
            bad: bad.into_iter().collect(),
            halt_after: None,
            events: Vec::new(),
        }
    }

    // The sectors asked for, per read, and whether it was served.
    fn reads(&self) -> Vec<(std::ops::Range<u32>, bool)> {
        let read = |e: &DriveEvent| match *e {
            DriveEvent::Read { lba, count, ok, .. } => Some((lba..lba + u32::from(count), ok)),
            DriveEvent::Speed(_) => None,
        };
        self.events.iter().filter_map(read).collect()
    }

    // Every sector asked for.
    fn lbas(&self) -> HashSet<u32> {
        self.reads()
            .into_iter()
            .flat_map(|(lbas, _)| lbas)
            .collect()
    }
}

impl freemkv_engine::sector::SectorSource for MockReader {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> freemkv_engine::error::Result<usize> {
        let bad = (lba..lba + u32::from(count)).find(|l| self.bad.contains(l));
        let ok = bad.is_none();
        self.events.push(DriveEvent::Read {
            lba,
            count,
            ok,
            recovery,
        });
        if let Some((after, halt)) = &self.halt_after
            && self.reads().len() >= *after
        {
            halt.cancel();
        }
        if let Some(bad) = bad {
            return Err(freemkv_engine::error::Error::DiscRead {
                sector: bad.into(),
                status: Some(0x02),
                sense: Some(freemkv_engine::ScsiSense {
                    sense_key: 0x02,
                    asc: 0x04,
                    ascq: 0x3E,
                }),
            });
        }
        let n = count as usize * 2048;
        for (at, sector) in (lba..).zip(buf[..n].chunks_mut(2048)) {
            sector.fill(lba_byte(at));
        }
        Ok(n)
    }

    fn capacity_sectors(&self) -> u32 {
        self.sectors
    }

    fn set_speed(&mut self, kbs: u16) {
        self.events.push(DriveEvent::Speed(kbs));
    }
}

// Per-LBA fill byte (never 0, so a hole is distinguishable from data).
fn lba_byte(lba: u32) -> u8 {
    (lba % 251) as u8 + 1
}

// Every sector in `lbas` of `img` must hold exactly the reader's pattern for its LBA.
fn assert_lba_stamped(img: &[u8], lbas: std::ops::Range<u32>) {
    for lba in lbas {
        let s = &img[lba as usize * 2048..(lba as usize + 1) * 2048];
        assert!(
            s.iter().all(|&b| b == lba_byte(lba)),
            "sector {lba} does not hold its own data (want {:#04x}, first byte {:#04x})",
            lba_byte(lba),
            s[0]
        );
    }
}

const SEC: u64 = freemkv_engine::consts::SECTOR_BYTES_U64;

/// A disc being ripped to an image in a directory of its own.
struct Rip {
    disc: Disc,
    iso: PathBuf,
    _dir: tempfile::TempDir,
}

fn rip(sectors: u32) -> Rip {
    let dir = tempfile::tempdir().unwrap();
    Rip {
        disc: blank_disc(sectors),
        iso: dir.path().join("disc.iso"),
        _dir: dir,
    }
}

impl Rip {
    /// Leaves an image of `sectors` sectors of `fill`.
    fn image_of(&self, fill: u8, sectors: usize) {
        std::fs::write(&self.iso, vec![fill; sectors * 2048]).unwrap();
    }

    /// Leaves the map of a disc of `sectors` sectors: `runs`, and the rest NonTried.
    fn map_of(&self, sectors: u32, runs: &[(Range<u32>, SectorStatus)]) {
        let total = u64::from(sectors) * SEC;
        let mut map = Mapfile::create(&self.map_path(), total, "test").unwrap();
        for (lbas, status) in runs {
            let (pos, len) = (u64::from(lbas.start) * SEC, lbas.len() as u64 * SEC);
            map.record(pos, len, *status).unwrap();
        }
        map.flush().unwrap();
    }

    fn map_path(&self) -> PathBuf {
        self.disc.mapfile_for(&self.iso)
    }

    fn map(&self) -> Mapfile {
        Mapfile::load(&self.map_path()).unwrap()
    }

    fn image(&self) -> Vec<u8> {
        std::fs::read(&self.iso).unwrap()
    }

    fn copy(&self, drive: &mut MockReader, multipass: bool) -> freemkv_engine::Result<CopyResult> {
        copy(&self.disc, drive, &self.iso, &copy_opts(multipass))
    }

    fn sweep(
        &self,
        drive: &mut dyn SectorSource,
        opts: &SweepOptions,
    ) -> freemkv_engine::Result<CopyResult> {
        sweep(&self.disc, drive, &self.iso, opts)
    }
}

fn copy_opts(multipass: bool) -> CopyOptions<'static> {
    CopyOptions {
        multipass,
        ..Default::default()
    }
}

fn sweep_opts(resume: bool, skip_on_error: bool) -> SweepOptions<'static> {
    SweepOptions {
        resume,
        skip_on_error,
        ..Default::default()
    }
}

fn is_another_discs<T>(r: freemkv_engine::Result<T>) -> bool {
    matches!(
        r,
        Err(Error::MapfileInvalid {
            kind: "disc-mismatch"
        })
    )
}

// ── A copy from the start ──

// The first pass reports the damage and the second, on a drive that reads it, clears it.
fn assert_a_second_pass_clears_the_damage(disc: &Disc, iso: &Path) {
    let mut drive = MockReader::with_bad(500, [100, 200, 300]);
    let first = copy(disc, &mut drive, iso, &copy_opts(true));
    let first = first.expect("bad sectors are a result, not an Err");
    assert!(!first.complete);
    assert!(first.bytes_unreadable + first.bytes_pending > 0);
    assert!(first.bytes_good > 0, "the readable sectors count");
    assert_eq!(first.bytes_total, 500 * SEC);
    assert!(disc.mapfile_for(iso).exists());

    let mut drive = MockReader::clean(500);
    let second = copy(disc, &mut drive, iso, &copy_opts(true)).unwrap();
    assert!(second.complete, "{second:?}");
    assert_eq!(second.bytes_unreadable, 0);
    assert_eq!(second.bytes_good, 500 * SEC);
    assert_eq!(second.bytes_total, 500 * SEC);
}

// The recovered sectors hold their own data, not the sweep's zero fill.
#[test]
fn a_second_copy_pass_clears_the_damage_a_sweep_left() {
    let r = rip(500);
    assert_a_second_pass_clears_the_damage(&r.disc, &r.iso);
    assert_lba_stamped(&r.image(), 0..500);
}

/// A disc whose `/dev/null` map, kept in the temp folder by the disc's title, is its own.
/// Unix only: Windows has no device where `set_len` fails.
#[cfg(unix)]
struct ToDevNull(Disc);

#[cfg(unix)]
impl ToDevNull {
    fn new(sectors: u32) -> Self {
        let unique = tempfile::tempdir().unwrap();
        let name = unique.path().file_name().unwrap().to_string_lossy();
        ToDevNull(Disc {
            meta_title: Some(format!("T{name}")),
            ..blank_disc(sectors)
        })
    }
}

#[cfg(unix)]
impl Drop for ToDevNull {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.mapfile_for(Path::new("/dev/null")));
    }
}

#[cfg(unix)]
#[test]
fn a_second_pass_to_dev_null_clears_the_damage() {
    let to = ToDevNull::new(500);
    assert_a_second_pass_clears_the_damage(&to.0, Path::new("/dev/null"));
}

#[cfg(unix)]
#[test]
fn a_clean_copy_to_dev_null_completes() {
    let to = ToDevNull::new(2000);
    let mut drive = MockReader::clean(2000);
    let r = copy(&to.0, &mut drive, Path::new("/dev/null"), &copy_opts(false)).unwrap();
    assert!(r.complete);
    assert_eq!(r.bytes_good, 2000 * SEC);
}

// 6000 sectors are 100 batches through the pipeline.
#[test]
fn a_clean_copy_writes_the_whole_disc() {
    let r = rip(6000);
    let res = r.copy(&mut MockReader::clean(6000), false).unwrap();
    assert!(res.complete && !res.halted, "{res:?}");
    assert_eq!((res.bytes_good, res.bytes_pending), (6000 * SEC, 0));
    assert_eq!(r.image().len() as u64, 6000 * SEC);
}

// No ciphertext is passed off as a decrypted image.
#[test]
fn a_decrypting_copy_without_a_key_is_refused_before_it_writes() {
    let keyless = aacs_state().version(2).bus_encryption(true).build();
    for (case, aacs, multipass) in [
        ("no key for the disc", Some(keyless), false),
        ("no cipher state at all", None, true),
    ] {
        let mut r = rip(300);
        (r.disc.encrypted, r.disc.aacs) = (true, aacs);
        let opts = CopyOptions {
            decrypt: true,
            ..copy_opts(multipass)
        };
        let mut drive = MockReader::clean(300);
        let res = copy(&r.disc, &mut drive, &r.iso, &opts);
        assert!(
            matches!(res, Err(Error::NoDiscKey { .. })),
            "{case}: {res:?}"
        );
        let written = std::fs::metadata(&r.iso).map_or(0, |m| m.len());
        assert_eq!(written, 0, "{case}");
        assert!(drive.events.is_empty(), "{case}");
    }
}

// The encrypted image is what `--raw` asks for.
#[test]
fn a_raw_copy_of_a_disc_without_a_key_writes_the_whole_image() {
    let mut r = rip(999);
    r.disc.encrypted = true;
    r.disc.aacs = Some(aacs_state().version(2).bus_encryption(true).build());
    let res = r.copy(&mut MockReader::clean(999), false).unwrap();
    assert!(res.complete);
    assert_eq!(res.bytes_good, 999 * SEC);
    assert_eq!(r.image().len() as u64, 999 * SEC);
}

// ── A sweep and damage ──

// One bad sector fails its whole batch of 32. The jump past it overshoots this small disc, so
// all the rest is left for a later pass, and nothing is given up yet.
#[test]
fn sweep_marks_bad_region_nontrimmed_and_engages_damage_jump() {
    let r = rip(1000);
    let mut drive = MockReader::with_bad(1000, [320]);
    r.sweep(&mut drive, &sweep_opts(false, true)).unwrap();
    let map = r.map();
    assert_eq!(map.ranges_with(&[Finished]), [(0, 320 * SEC)]);
    assert_eq!(map.ranges_with(&[NonTrimmed]), [(320 * SEC, 680 * SEC)]);
    let stats = map.stats();
    assert_eq!(stats.bytes_good, 320 * SEC);
    assert_eq!(stats.bytes_retryable, 680 * SEC);
    assert_eq!(stats.bytes_unreadable, 0);
}

#[test]
fn a_plain_copy_aborts_on_the_first_bad_sector_instead_of_holing_the_iso() {
    let r = rip(1000);
    let mut drive = MockReader::with_bad(1000, [320]);
    let err = r.sweep(&mut drive, &SweepOptions::default()).unwrap_err();
    assert!(matches!(err, Error::DiscRead { .. }), "{err:?}");
    assert!(r.map().ranges_with(&[NonTrimmed]).is_empty());
}

// A multipass first pass asks for reads that fail fast, a plain copy for the drive's own hard
// retries. Only the flag on the read shows it.
#[test]
fn the_drive_retry_lever_is_the_inverse_of_skip_on_error() {
    for skip_on_error in [true, false] {
        let mut drive = MockReader::clean(128);
        let opts = sweep_opts(false, skip_on_error);
        rip(128).sweep(&mut drive, &opts).unwrap();
        let asked = |e: &DriveEvent| match e {
            DriveEvent::Read { recovery, .. } => Some(*recovery),
            DriveEvent::Speed(_) => None,
        };
        let asked: HashSet<bool> = drive.events.iter().filter_map(asked).collect();
        assert_eq!(
            asked,
            HashSet::from([!skip_on_error]),
            "skip={skip_on_error}"
        );
    }
}

// Full speed again only after 16 good batches in a row: on the first one the drive would swing
// between its slowest and fastest across a damaged region.
#[test]
fn damage_drops_the_drive_speed_and_a_clean_run_restores_it() {
    let mut drive = MockReader::with_bad(4000, [320]);
    // Batches of one sector keep the jump small, so that 16 good ones follow on this disc.
    let opts = SweepOptions {
        batch_sectors: Some(1),
        ..sweep_opts(false, true)
    };
    rip(4000).sweep(&mut drive, &opts).unwrap();

    let seen = &drive.events;
    assert_eq!(seen.first(), Some(&DriveEvent::Speed(0xFFFF)));
    let slowest = |e: &DriveEvent| *e == DriveEvent::Speed(0);
    let slow_at = seen.iter().position(slowest).expect("damage slows it");
    let after = &seen[slow_at + 1..];
    let fastest = |e: &DriveEvent| *e == DriveEvent::Speed(0xFFFF);
    let restored = after.iter().position(fastest).expect("fast again");
    let good = |e: &&DriveEvent| matches!(e, DriveEvent::Read { ok: true, .. });
    assert_eq!(after[..restored].iter().filter(good).count(), 16);
}

// A reader that delivers less than it was asked for leaves the previous block in the rest of
// the buffer: that must not reach the image as this block's data.
#[test]
fn a_short_read_is_a_failed_read_and_never_reaches_the_image() {
    struct ShortAfterFirstBlock(bool);
    impl SectorSource for ShortAfterFirstBlock {
        fn read_sectors(
            &mut self,
            _lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> freemkv_engine::Result<usize> {
            let first = !std::mem::replace(&mut self.0, true);
            let (fill, n) = if first {
                (0xBB, count as usize * 2048)
            } else {
                (0x11, 2048)
            };
            buf[..n].fill(fill);
            Ok(n)
        }
        fn capacity_sectors(&self) -> u32 {
            64
        }
    }

    let r = rip(64);
    let opts = SweepOptions {
        batch_sectors: Some(8),
        ..sweep_opts(false, false)
    };
    let err = r.sweep(&mut ShortAfterFirstBlock(false), &opts);
    let err = err.expect_err("a short transfer is no partial success");
    assert!(
        matches!(
            err,
            Error::DiscRead {
                sector: 8,
                sense: None,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(r.map().stats().bytes_good, 8 * SEC, "the one whole block");
    assert!(!r.image()[8 * 2048..].contains(&0xBB));
}

// The image is as long as the disc even when the sweep stops early, or the next run throws the
// map away and starts over; and it holds nothing of what was there before.
#[test]
fn a_stopped_sweep_leaves_a_full_length_image_without_old_bytes() {
    for (case, resume, old) in [
        ("a fresh sweep over an old image", false, 400),
        ("a resume into an empty image", true, 0),
    ] {
        let r = rip(400);
        r.image_of(0xFF, old);
        if resume {
            r.map_of(400, &[]);
        }
        let op = Halt::new();
        let mut drive = MockReader::clean(400);
        drive.halt_after = Some((2, op.clone()));
        let opts = sweep_opts(resume, true);
        let out = sweep_with(&op, &r.disc, &mut drive, &r.iso, &opts);
        assert!(out.value().unwrap().halted, "{case}: part is never reached");
        let image = r.image();
        assert_eq!(image.len() as u64, 400 * SEC, "{case}");
        assert!(!image.contains(&0xFF), "{case}");
    }
}

// ── Resuming ──

// A map that is not of this disc's size, does not parse, or has no image to go with it cannot
// say what is already read: trusting it would leave holes in the image.
#[test]
fn a_resume_that_cannot_trust_its_map_reads_the_whole_disc() {
    type Leave = fn(&Rip);
    let cases: [(&str, Leave); 5] = [
        ("the map of a smaller disc", |r| {
            r.map_of(100, &[(0..100, Finished)]);
            r.image_of(0, 100);
        }),
        ("the map of a larger disc", |r| {
            r.map_of(300, &[(0..100, Finished)]);
            r.image_of(0, 300);
        }),
        ("a finished map and an empty image", |r| {
            r.map_of(200, &[(0..200, Finished)]);
            r.image_of(0, 0);
        }),
        ("a map with progress and no image", |r| {
            r.map_of(200, &[(0..100, Finished)]);
        }),
        ("a corrupt map", |r| {
            std::fs::write(r.map_path(), "not a mapfile\nxxxx\n").unwrap();
            r.image_of(0, 200);
        }),
    ];
    for (case, leave) in cases {
        let r = rip(200);
        leave(&r);
        let mut drive = MockReader::clean(200);
        let res = r.sweep(&mut drive, &sweep_opts(true, true));
        let res = res.unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert_eq!(res.bytes_total, 200 * SEC, "{case}");
        assert_eq!(res.bytes_good, 200 * SEC, "{case}");
        assert_eq!(drive.lbas(), (0..200).collect::<HashSet<_>>(), "{case}");
        let map = r.map();
        assert_eq!(map.total_size(), 200 * SEC, "{case}");
        assert_eq!(map.stats().bytes_good, 200 * SEC, "{case}");
        let image = r.image();
        assert_eq!(image.len() as u64, 200 * SEC, "{case}");
        assert_lba_stamped(&image, 0..200);
    }
}

#[test]
fn a_copy_over_a_smaller_disc_s_map_reads_the_whole_disc() {
    for multipass in [true, false] {
        let r = rip(200);
        r.map_of(100, &[(0..100, Finished)]);
        r.image_of(0, 100);
        let res = r.copy(&mut MockReader::clean(200), multipass).unwrap();
        assert_eq!(res.bytes_good, 200 * SEC);
        assert_eq!(r.map().total_size(), 200 * SEC);
        assert_lba_stamped(&r.image(), 0..200);
    }
}

// The image is gone or cut: the lost part is read again whatever the map says of it, and what
// the image still holds is kept, for a damaged disc may not give it twice.
#[test]
fn a_copy_reads_again_what_its_image_lost_and_keeps_the_rest() {
    for status in [NonTried, NonTrimmed, Unreadable, Finished] {
        for (multipass, held) in [(true, 0), (true, 100), (false, 0), (false, 100)] {
            let case = format!("{status:?} multipass={multipass} held={held}");
            let r = rip(200);
            r.map_of(200, &[(0..150, Finished), (150..200, status)]);
            if held > 0 {
                r.image_of(0xFF, held);
            }
            let mut drive = MockReader::clean(200);
            let res = r.copy(&mut drive, multipass);
            let res = res.unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert_eq!(res.bytes_good, 200 * SEC, "{case}");
            assert_eq!(
                drive.lbas(),
                (held as u32..200).collect::<HashSet<_>>(),
                "{case}"
            );
            let image = r.image();
            assert_eq!(image.len() as u64, 200 * SEC, "{case}");
            assert!(image[..held * 2048].iter().all(|&b| b == 0xFF), "{case}");
            assert_lba_stamped(&image, held as u32..200);
        }
    }
}

// Issued again, a copy reads what was never tried, and only that: not what it has, not what is
// permanently lost, and what may still be recovered only once nothing is left untried.
#[test]
fn a_copy_issued_again_reads_only_what_was_never_tried() {
    type Case<'a> = (
        &'a str,
        bool,
        &'a [(Range<u32>, SectorStatus)],
        Range<u32>,
        [u64; 3],
    );
    // The reads, and the good, unreadable and pending sectors after them.
    let cases: [Case<'_>; 6] = [
        ("finished", true, &[(0..200, Finished)], 0..0, [200, 0, 0]),
        (
            "the rest is lost",
            true,
            &[(0..150, Finished), (150..200, Unreadable)],
            0..0,
            [150, 50, 0],
        ),
        (
            "interrupted, multipass",
            true,
            &[(0..100, Finished)],
            100..200,
            [200, 0, 0],
        ),
        (
            "interrupted, plain",
            false,
            &[(0..100, Finished)],
            100..200,
            [200, 0, 0],
        ),
        (
            "interrupted, part lost",
            true,
            &[(0..100, Finished), (100..150, Unreadable)],
            150..200,
            [150, 50, 0],
        ),
        (
            "interrupted, part to retry",
            true,
            &[(0..100, Finished), (100..150, NonTrimmed)],
            150..200,
            [150, 0, 50],
        ),
    ];
    for (case, multipass, runs, read, sectors) in cases {
        let r = rip(200);
        r.map_of(200, runs);
        r.image_of(0xFF, 200);
        let mut drive = MockReader::clean(200);
        let res = r.copy(&mut drive, multipass);
        let res = res.unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert_eq!(drive.lbas(), read.clone().collect::<HashSet<_>>(), "{case}");
        let got = [res.bytes_good, res.bytes_unreadable, res.bytes_pending];
        assert_eq!(got, sectors.map(|n| n * SEC), "{case}");
        assert_eq!(res.complete, sectors[0] == 200, "{case}");
        assert_eq!(r.map().stats().bytes_nontried, 0, "{case}");
        // What was read is in the image, and the rest of it is as it was.
        let mut image = r.image();
        assert_eq!(image.len() as u64, 200 * SEC, "{case}");
        assert_lba_stamped(&image, read.clone());
        image.drain(read.start as usize * 2048..read.end as usize * 2048);
        assert!(image.iter().all(|&b| b == 0xFF), "{case}");
    }
}

// The bad bytes are the pending and the unreadable ones added up: taken from each other, equal
// counts would look like no damage.
#[test]
fn equal_pending_and_unreadable_counts_still_route_to_a_patch_pass() {
    let r = rip(200);
    let runs = [
        (0..100, Finished),
        (100..150, Unreadable),
        (150..200, NonTrimmed),
    ];
    r.map_of(200, &runs);
    r.image_of(0, 200);
    let res = r.copy(&mut MockReader::clean(200), true).unwrap();
    assert!(res.recovered_this_pass > 0);
    assert!(res.bytes_good >= 150 * SEC, "{res:?}");
}

// ── A stale map in the way of a fresh sweep ──

#[test]
fn sweep_fresh_aborts_when_stale_mapfile_unremovable() {
    let r = rip(500);
    std::fs::create_dir(r.map_path()).unwrap();
    std::fs::write(r.map_path().join("occupant"), "x").unwrap();
    let res = r.sweep(&mut MockReader::clean(500), &sweep_opts(false, true));
    assert!(res.is_err());
}

// One that loads but cannot be deleted (its folder is read-only) must not be taken over by the
// fresh sweep, which would skip all it calls Finished.
#[cfg(unix)]
#[test]
fn sweep_fresh_refuses_to_inherit_a_stale_mapfile_it_cannot_remove() {
    use std::os::unix::fs::PermissionsExt;
    struct ReadOnly<'a>(&'a Path);
    impl ReadOnly<'_> {
        fn mode(&self, mode: u32) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(mode));
        }
    }
    impl Drop for ReadOnly<'_> {
        fn drop(&mut self) {
            self.mode(0o755);
        }
    }
    let r = rip(64);
    r.map_of(64, &[(0..64, Finished)]);
    r.image_of(0x55, 64);
    let dir = ReadOnly(r.iso.parent().unwrap());
    dir.mode(0o555);
    if std::fs::write(dir.0.join("probe"), "x").is_ok() {
        eprintln!("skipped: directory permissions do not bind (root?)");
        return;
    }
    let res = r.sweep(&mut MockReader::clean(64), &sweep_opts(false, true));
    assert!(res.is_err());
    assert!(r.image() == [0x55; 64 * 2048], "the image is untouched");
}

// Which disc the map is of matters only to a resume.
#[test]
fn a_fresh_sweep_over_a_different_discs_mapfile_starts_over() {
    let mut r = rip(128);
    r.disc.aacs = Some(aacs_state().volume_id([0xAA; 16]).build());
    let fresh = sweep_opts(false, true);
    r.sweep(&mut MockReader::clean(128), &fresh).unwrap();
    assert!(
        r.map().vid_fingerprint().is_some(),
        "the map names its disc"
    );

    r.disc.aacs = None;
    r.sweep(&mut MockReader::clean(128), &fresh).unwrap();
    assert_eq!(r.map().vid_fingerprint(), None, "not inherited");
    assert_eq!(r.map().stats().bytes_good, 128 * SEC);
}

// Resumed, the image would be spliced from two discs. Their sizes are the same, so only the
// identity can tell.
#[test]
fn mapfile_from_a_different_disc_is_refused() {
    let mut r = rip(300);
    r.map_of(300, &[(0..200, Finished)]);
    let mut map = r.map();
    map.set_disc_hash(&"a".repeat(40));
    map.flush().unwrap();
    r.image_of(0, 300);
    r.disc.encrypted = true;
    r.disc.aacs = Some(aacs_state().disc_hash("b".repeat(40)).build());

    let mut drive = MockReader::clean(300);
    let copied = r.copy(&mut drive, true);
    assert!(is_another_discs(copied), "copy");
    let opts = PatchOptions::for_patch_pass(false, None);
    let patched = patch(&r.disc, &mut drive, &r.iso, &opts);
    assert!(is_another_discs(patched), "patch");
}

// ── Patching ──

// A Stop from the front end ends the pass at the next check between two reads, and the report
// and the map stay honest: both decide how the next pass goes on.
#[test]
fn cancelling_reporter_stops_the_patch_chain_promptly() {
    struct CancelOnFirstTick(Halt);
    impl freemkv_engine::Events for CancelOnFirstTick {
        fn event(&self, e: &freemkv_engine::event::Event<'_>) {
            if let freemkv_engine::event::Event::Pass(_) = e {
                self.0.cancel();
            }
        }
    }
    let r = rip(500);
    let mut drive = MockReader::with_bad(500, 100..160);
    r.copy(&mut drive, true).unwrap();

    let mut drive = MockReader::with_bad(500, 100..160);
    let op = Halt::new();
    let reporter = CancelOnFirstTick(op.clone());
    let opts = PatchOptions::for_patch_pass(false, Some(&reporter));
    let out = patch_with(&op, &r.disc, &mut drive, &r.iso, &opts);
    let out = out.value().unwrap();
    assert!(out.halted);
    let reads = drive.reads();
    assert_eq!(reads.len(), 1, "the first read ticks: {reads:?}");

    let sum = out.bytes_good + out.bytes_unreadable + out.bytes_pending;
    assert_eq!(sum, 500 * SEC, "every byte is accounted for");
    // Only the end of the recovery gives sectors up: a resume would skip them for good.
    assert_eq!(out.bytes_unreadable, 0);
    // The one read may have hit good sectors, skipped beside the damage.
    let served = reads.iter().filter(|(_, ok)| *ok);
    let served: u64 = served.map(|(lbas, _)| lbas.len() as u64 * SEC).sum();
    assert_eq!(out.bytes_recovered_this_pass, served);

    let map = r.map();
    let st = map.stats();
    assert_eq!(
        (st.bytes_good, st.bytes_unreadable, st.bytes_pending),
        (out.bytes_good, out.bytes_unreadable, out.bytes_pending),
        "the map says the same"
    );
    let retryable = map.ranges_with(&[NonTrimmed]);
    let retryable: u64 = retryable.iter().map(|(_, size)| size).sum();
    assert!(retryable >= 60 * SEC, "{retryable} bytes to retry");
}

// `ddrescue -b 512` leaves ranges that start inside a sector. The whole sector is read: written
// at the raw offset its bytes would be shifted, and called Finished.
#[test]
fn unaligned_mapfile_ranges_never_produce_unaligned_records() {
    let r = rip(300);
    r.map_of(300, &[(0..100, Finished)]);
    let mut map = r.map();
    map.record(100 * SEC + 512, 1024, NonTrimmed).unwrap();
    map.flush().unwrap();
    r.image_of(0, 300);

    let opts = PatchOptions::for_patch_pass(false, None);
    patch(&r.disc, &mut MockReader::clean(300), &r.iso, &opts).unwrap();

    let good = r.map().ranges_with(&[Finished]);
    let aligned = |&(pos, size): &(u64, u64)| pos % SEC == 0 && size % SEC == 0;
    assert!(good.iter().all(aligned), "{good:?}");
    let (from, to) = (100 * SEC + 512, 100 * SEC + 512 + 1024);
    let recovered = good.iter().any(|&(p, n)| p <= from && p + n >= to);
    assert!(recovered, "{good:?}");
    let image = r.image();
    assert_lba_stamped(&image, 100..101);
    assert!(image[101 * 2048..102 * 2048].iter().all(|&b| b == 0));
}

// ── Decrypting, and what the map says of the keys ──

// KU §4.1 (J6): the mapfile holds no key byte and no raw VID, only fingerprints, even from a
// rip that decrypted with a real unit key and read the disc's VID.
#[test]
fn the_mapfile_header_never_carries_the_unit_keys() {
    use freemkv_engine::aacs::types::UnitKey;
    use freemkv_engine::keys::{KeyRing, KeyScope};
    use freemkv_engine::test_util::{BdFile, encrypted_bd_image, unit_key_ro};

    struct Pool([u8; 16]);
    impl freemkv_engine::KeySource for Pool {
        fn get_unit_keys(
            &self,
            _ctx: &dyn freemkv_engine::keysource::ResolveCtx,
        ) -> Result<Vec<UnitKey>, freemkv_engine::keysource::Error> {
            Ok(vec![UnitKey::new(1, self.0)])
        }
        fn label(&self) -> &'static str {
            "keydb"
        }
    }

    const KEY: [u8; 16] = [0xAB; 16];
    let uk_ro = unit_key_ro(
        freemkv_engine::aacs::mkb::AacsVersion::V10,
        &[[0u8; 16]],
        &[1],
    );
    let clip = BdFile::new("BDMV/STREAM/00001.m2ts", 30, Some(KEY));
    let fx = encrypted_bd_image(&[clip], &uk_ro);
    let mut r = rip((fx.image.len() / 2048) as u32);
    r.disc.format = DiscFormat::BluRay;
    r.disc.encrypted = true;
    r.disc.aacs = Some(aacs_state().uk_ro(uk_ro).volume_id([0x11; 16]).build());
    let mut drive = fx.source();
    let factory: freemkv_engine::KeySourceFactory =
        Arc::new(|| vec![Box::new(Pool(KEY)) as Box<dyn freemkv_engine::KeySource>]);
    let acquired = KeyRing::acquire_for_disc(
        &r.disc,
        &mut drive,
        KeyScope::WholeDisc,
        &factory,
        Default::default(),
        &freemkv_engine::Ctx::default(),
    );
    let opts = SweepOptions {
        decrypt: true,
        keys: Some(acquired.expect("the key opens the clip").keys),
        ..sweep_opts(false, true)
    };
    r.sweep(&mut drive, &opts).unwrap();

    let at = fx.files[0].0 as usize * 2048;
    let unit = at..at + 6144;
    assert_ne!(r.image()[unit.clone()], fx.image[unit], "the key was used");
    let text = std::fs::read_to_string(r.map_path()).unwrap();
    assert!(!text.contains("freemkv-uk"), "{text}");
    for needle in ["ab".repeat(16), "AB".repeat(16), "11".repeat(16)] {
        assert!(!text.contains(&needle), "key/VID bytes on disk: {text}");
    }
    let map = r.map();
    assert!(map.legacy_key_fingerprints().is_empty());
    let vid = freemkv_engine::vid_fingerprint(&[0x11; 16]);
    assert_eq!(map.vid_fingerprint(), Some(vid));
}

/// ...and so for a disc that no key was found for.
#[test]
fn the_mapfile_header_carries_only_the_vid_fingerprint() {
    let mut r = rip(64);
    r.disc.aacs = Some(aacs_state().version(2).volume_id([0x11; 16]).build());
    let mut drive = MockReader::clean(64);
    r.sweep(&mut drive, &sweep_opts(false, true)).unwrap();

    let text = std::fs::read_to_string(r.map_path()).unwrap();
    assert!(!text.contains("freemkv-vid:"), "{text}");
    assert!(!text.contains(&"11".repeat(16)), "{text}");
    let vid = freemkv_engine::vid_fingerprint(&[0x11; 16]);
    assert_eq!(r.map().vid_fingerprint(), Some(vid));
}

// Exactly the library's descramble of the scrambled sectors, and the clear ones (file system,
// navigation) untouched.
#[test]
fn a_decrypting_css_sweep_descrambles_the_scrambled_sectors() {
    fn scrambled(lba: u32) -> bool {
        (32..64).contains(&lba)
    }
    // A sector as the disc holds it.
    fn raw_sector(lba: u32) -> [u8; 2048] {
        let mut s: [u8; 2048] = std::array::from_fn(|i| {
            (lba as u8)
                .wrapping_mul(7)
                .wrapping_add((i as u8).wrapping_mul(31))
        });
        // A DVD-Video pack: pack header (no stuffing), a video PES at 0x0E whose MPEG-2
        // flags byte (0x14) carries the CSS scramble bits 4-5; 0x14 alone is no evidence.
        s[0x00..0x04].copy_from_slice(&[0x00, 0x00, 0x01, 0xBA]);
        s[4] = 0x44; // '01': a 13818-1 pack (an 11172-1 pack cannot be CSS)
        s[0x0D] = 0xF8;
        s[0x0E..0x12].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0]);
        s[0x14] = if scrambled(lba) { 0xB0 } else { 0x80 };
        s
    }

    let css = freemkv_engine::css::CssState {
        title_key: [0x11, 0x22, 0x33, 0x44, 0x55],
        crack_span: None,
    };
    let mut r = rip(96);
    r.disc.format = DiscFormat::Dvd;
    r.disc.content_format = ContentFormat::DvdPs;
    r.disc.encrypted = true;
    r.disc.css = Some(css.clone());
    let mut drive = fn_reader(96, |lba, _, buf| {
        for (at, sector) in (lba..).zip(buf.chunks_mut(2048)) {
            sector.copy_from_slice(&raw_sector(at));
        }
        Ok(())
    });
    let opts = SweepOptions {
        decrypt: true,
        ..sweep_opts(false, true)
    };
    r.sweep(&mut drive, &opts).unwrap();

    let image = r.image();
    assert_eq!(image.len() as u64, 96 * SEC);
    for (lba, got) in (0..).zip(image.chunks(2048)) {
        let raw = raw_sector(lba);
        let mut want = raw;
        if scrambled(lba) {
            freemkv_engine::css::descramble_sector(&css, &mut want);
            assert_ne!(want, raw, "descrambling changes sector {lba}");
            assert_eq!(got[0x14] & 0x30, 0, "sector {lba} keeps its flag");
        }
        assert!(got == want, "sector {lba}");
    }
}
