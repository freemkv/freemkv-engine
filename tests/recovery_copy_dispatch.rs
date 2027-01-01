//! Recovery regression tests relocated from `libfreemkv`'s `src/disc/mod.rs`
//! inline test module when the recovery strategy moved into this crate.
//!
//! They drive the public `copy` / `sweep` / `patch` verbs end-to-end against a
//! synthetic `SectorSource`, so they live in `tests/` rather than inline: they
//! guard the copy-dispatch tree, the resume/mapfile reconciliation matrix, the
//! pre-flight decrypt gate, and the Pass-1 damage-jump bookkeeping.

use freemkv_engine::{
    CopyOptions, DamageSeverity, Mapfile, SectorStatus, SweepOptions, classify_damage,
};
use libfreemkv::disc::{AacsState, DiscRegion};
use libfreemkv::{ContentFormat, Disc, DiscFormat};

// ─── classify_damage severity thresholds ────────────────────────────────────

#[test]
fn clean_when_no_damage() {
    assert_eq!(classify_damage(0, 0.0), DamageSeverity::Clean);
}
#[test]
fn cosmetic_for_a_handful() {
    assert_eq!(classify_damage(1, 5.0), DamageSeverity::Cosmetic);
    assert_eq!(classify_damage(50, 999.0), DamageSeverity::Cosmetic);
}
#[test]
fn moderate_threshold_by_sectors() {
    assert_eq!(classify_damage(51, 0.0), DamageSeverity::Moderate);
}
#[test]
fn moderate_threshold_by_time() {
    assert_eq!(classify_damage(10, 1_000.0), DamageSeverity::Moderate);
}
#[test]
fn serious_threshold_by_sectors() {
    assert_eq!(classify_damage(500, 0.0), DamageSeverity::Serious);
}
#[test]
fn serious_threshold_by_time() {
    assert_eq!(classify_damage(10, 30_000.0), DamageSeverity::Serious);
}

struct MockReader {
    total_sectors: u32,
    bad_sectors: std::collections::HashSet<u32>,
}

impl libfreemkv::sector::SectorSource for MockReader {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::error::Result<usize> {
        let n = count as usize * 2048;
        for i in 0..count {
            if self.bad_sectors.contains(&(lba + i as u32)) {
                return Err(libfreemkv::error::Error::DiscRead {
                    sector: (lba + i as u32) as u64,
                    status: Some(0x02),
                    sense: Some(libfreemkv::ScsiSense {
                        sense_key: 0x02,
                        asc: 0x04,
                        ascq: 0x3E,
                    }),
                });
            }
        }
        for i in 0..count as usize {
            buf[i * 2048..(i + 1) * 2048].fill(lba_byte(lba + i as u32));
        }
        Ok(n)
    }

    fn capacity_sectors(&self) -> u32 {
        self.total_sectors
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

fn make_test_disc(sectors: u32, name: &str) -> Disc {
    Disc {
        volume_id: name.into(),
        meta_title: Some(name.into()),
        format: DiscFormat::Uhd,
        capacity_sectors: sectors,
        capacity_bytes: sectors as u64 * 2048,
        layers: 1,
        titles: Vec::new(),
        region: DiscRegion::Free,
        aacs: None,
        css: None,
        encrypted: false,
        aacs_error: None,
        css_error: None,
        layer_map: None,
        content_format: ContentFormat::BdTs,
    }
}

// A disc title unique to this process+call, so a stale mapfile left by a killed prior run is
// never mistaken for this run's.
#[cfg(unix)]
fn unique_title(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}-{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn aacs_v2() -> AacsState {
    libfreemkv::test_util::aacs_state()
        .version(2)
        .bus_encryption(true)
        .build()
}

// A multipass copy over a damaged region completes rather than erroring.
// (`sweep_to_dev_null_real` below covers the `/dev/null` character device.)
#[test]
fn multipass_copy_over_bad_sectors_returns_a_damage_report_not_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("test.iso");
    let sectors: u32 = 1000;
    let bad: std::collections::HashSet<u32> = [500u32, 501, 502].into_iter().collect();
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: bad,
    };
    let disc = make_test_disc(sectors, "T1");
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts)
        .expect("a multipass copy over bad sectors is a reported result, not an Err");
    // `is_ok()` alone constrained nothing. Three bad sectors must show up as
    // damage and the rip must not claim to be complete.
    assert!(
        !result.complete,
        "a disc with unreadable sectors is not complete"
    );
    assert!(
        result.bytes_unreadable + result.bytes_pending > 0,
        "three dead sectors must be accounted for somewhere"
    );
    assert!(
        result.bytes_good > 0,
        "the readable 997 sectors must be recovered"
    );
    assert_eq!(result.bytes_total, sectors as u64 * 2048);
}

// disc→ISO correctness gate: a DECRYPTING copy (not --raw) of an AACS disc
// with no resolved key must ERROR before reading any sector, never write
// ciphertext. Asserts error code NoDiscKey and that no ISO was produced.
#[test]
fn copy_decrypting_aacs_no_key_errors_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("garbage.iso");
    let sectors: u32 = 999; // 3-aligned for AACS units
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let mut disc = make_test_disc(sectors, "UHD");
    disc.encrypted = true;
    disc.aacs = Some(aacs_v2()); // encrypted, no unit key → None
    let opts = CopyOptions {
        decrypt: true, // NOT --raw → decryption is required
        multipass: false,
        progress: None,
        halt: None,
        keys: None,
    };
    let err = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts)
        .expect_err("decrypting copy of AACS-no-key disc must error pre-flight");
    assert_eq!(
        err.code(),
        libfreemkv::error::Error::NoDiscKey {
            disc_hash: String::new()
        }
        .code(),
        "must surface NoDiscKey, not silently write ciphertext"
    );
    // No partial/garbage ISO: the gate fired before the sweep opened/sized
    // the file, so either the file doesn't exist or it's empty.
    let produced = std::fs::metadata(&iso_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(produced, 0, "no ciphertext ISO may be written");
}

/// The same disc under `--raw` (`decrypt: false`) must PROCEED: the gate is
/// a no-op for raw, the sweep runs as a pass-through and writes the
/// encrypted image the user asked for. Proves the gate doesn't over-fire.
#[test]
fn copy_raw_aacs_no_key_proceeds() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("raw.iso");
    let sectors: u32 = 999;
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let mut disc = make_test_disc(sectors, "UHD");
    disc.encrypted = true;
    disc.aacs = Some(aacs_v2());
    let opts = CopyOptions {
        decrypt: false, // --raw: no decryption, no key needed
        multipass: false,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts)
        .expect("--raw copy of an encrypted disc must proceed (the encrypted image is the goal)");
    // Mirror of the blocked case above (checks the ISO is EMPTY). `is_ok()`
    // alone let an over-firing gate silently no-op and still pass as
    // "proceeded" — proceeding must mean the whole image is on disk.
    assert!(result.complete, "a clean raw copy completes");
    let produced = std::fs::metadata(&iso_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        produced,
        sectors as u64 * 2048,
        "the full ciphertext image must be written"
    );
    assert_eq!(result.bytes_good, sectors as u64 * 2048);
}

// `/dev/null` is a POSIX character device; the `*dev_null*` tests exercise writing
// to it where `set_len` returns ENODEV. Windows has no equivalent, so these
// tests are gated to unix rather than pretend the coverage is cross-platform.
#[cfg(unix)]
#[test]
fn sweep_to_dev_null_real() {
    let sectors: u32 = 1000;
    let bad: std::collections::HashSet<u32> = [500u32, 501, 502].into_iter().collect();
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: bad,
    };
    let disc = make_test_disc(sectors, &unique_title("T2"));
    let _cleanup = CleanupGuard(disc.mapfile_for(std::path::Path::new("/dev/null")));
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, std::path::Path::new("/dev/null"), &opts)
        .expect("sweep to /dev/null must not fail with ENODEV");
    // `is_ok()` alone constrained nothing. Like the regular-file multipass test,
    // accounting must show the damage: a sink swallowing bytes excuses nothing.
    assert!(
        !result.complete,
        "a disc with unreadable sectors is not complete, sink notwithstanding"
    );
    assert!(
        result.bytes_unreadable + result.bytes_pending > 0,
        "three dead sectors must be accounted for even when writing to /dev/null"
    );
    assert!(
        result.bytes_good > 0,
        "the readable 997 sectors must be counted as read"
    );
    assert_eq!(result.bytes_total, sectors as u64 * 2048);
}

// End-to-end Pass-1 sweep asserting the RESULTING MAPFILE (good region Finished, damage region
// + jump gap NonTrimmed, full coverage, no overlap).
#[test]
fn sweep_marks_bad_region_nontrimmed_and_engages_damage_jump() {
    let sectors: u32 = 1000;
    // One bad sector at LBA 320 fails the entire ECC batch [320,352).
    // batch=32 for UHD, so [0,320) = 10 clean batches before the failure.
    let bad: std::collections::HashSet<u32> = [320u32].into_iter().collect();
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: bad,
    };
    let disc = make_test_disc(sectors, "DJ");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("dj.iso");
    let opts = SweepOptions {
        decrypt: false,
        resume: false,
        batch_sectors: None, // → ecc batch (32) for UHD
        skip_on_error: true, // multipass → damage-jump engaged
        progress: None,
        halt: None,
        keys: None,
    };
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts).expect("sweep");

    let mf = Mapfile::load(&disc.mapfile_for(&iso_path)).expect("load mapfile");
    let good = mf.ranges_with(&[SectorStatus::Finished]);
    let bad_ranges = mf.ranges_with(&[SectorStatus::NonTrimmed]);
    const SEC: u64 = libfreemkv::consts::SECTOR_BYTES_U64;
    let disc_bytes = sectors as u64 * SEC;

    // The first failing batch starts at LBA 320; everything before it read
    // cleanly and must be Finished.
    let good_bytes: u64 = good.iter().map(|(_, sz)| sz).sum();
    assert!(
        good_bytes > 0,
        "leading clean region must be marked Finished"
    );
    assert!(
        good.iter().all(|(pos, sz)| pos + sz <= 320 * SEC),
        "all Finished bytes must lie before the bad batch at LBA 320; got {good:?}"
    );
    // The clean lead is the 10 batches [0,320) = 320 sectors.
    assert_eq!(
        good_bytes,
        320 * SEC,
        "exactly the 320 clean sectors before the failure are Finished"
    );

    // The bad region must be NonTrimmed and must START at the failed batch.
    assert!(
        !bad_ranges.is_empty(),
        "the failed batch must produce a NonTrimmed range"
    );
    let bad_bytes: u64 = bad_ranges.iter().map(|(_, sz)| sz).sum();
    let (first_bad_pos, _) = bad_ranges[0];
    assert_eq!(
        first_bad_pos,
        320 * SEC,
        "NonTrimmed must begin at the failed ECC batch (LBA 320)"
    );

    // Damage-jump proof: a single ECC batch is 32 sectors, so if only the
    // failed batch were marked, NonTrimmed would be ~32 sectors. The fast-jump
    // overshoots this disc, zero-filling the whole tail — proving the jump engaged.
    assert!(
        bad_bytes > 32 * SEC,
        "NonTrimmed span ({} sectors) must exceed a single ECC batch — proves \
         the damage-jump skipped ahead and zero-filled the gap",
        bad_bytes / SEC
    );
    // Specifically: the jump overshoots EOF, so the whole tail [320,1000) is
    // NonTrimmed.
    assert_eq!(
        bad_bytes,
        (sectors as u64 - 320) * SEC,
        "the damage-jump overshoots EOF → the entire tail is NonTrimmed"
    );

    // Whole-disc coverage with no gaps/overlap: Finished + NonTrimmed = disc.
    assert_eq!(
        good_bytes + bad_bytes,
        disc_bytes,
        "Finished + NonTrimmed must cover the whole disc exactly"
    );
    // Stats agree with the range view.
    let stats = mf.stats();
    assert_eq!(stats.bytes_good, good_bytes, "stats.bytes_good vs ranges");
    assert_eq!(
        stats.bytes_retryable, bad_bytes,
        "NonTrimmed counts as retryable in stats"
    );
    assert!(
        stats.bytes_unreadable == 0,
        "Pass-1 never promotes to Unreadable (that's a later pass's job)"
    );
}

// Regression (finding 6): sweep() resume against a mapfile whose total_size
// != the real disc size must DOWNGRADE to a fresh full sweep covering
// [0, capacity), not reuse the stale mapfile. Mirrors copy()'s reconciliation.
#[test]
fn sweep_resume_downgrades_on_size_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("mismatch.iso");

    // First sweep: a small disc → mapfile sized to small_sectors.
    let small_sectors: u32 = 500;
    let mut small_reader = MockReader {
        total_sectors: small_sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let small_disc = make_test_disc(small_sectors, "SMALL");
    let opts0 = SweepOptions {
        decrypt: false,
        resume: false,
        batch_sectors: None,
        skip_on_error: true,
        progress: None,
        halt: None,
        keys: None,
    };
    freemkv_engine::sweep(&small_disc, &mut small_reader, &iso_path, &opts0)
        .expect("initial small sweep");
    let mf = small_disc.mapfile_for(&iso_path);
    assert_eq!(
        Mapfile::load(&mf).unwrap().total_size(),
        small_sectors as u64 * 2048,
        "precondition: mapfile reflects the small disc"
    );

    // Now a LARGER disc resumes against that stale (under-cover) mapfile.
    // The reconciliation must force a fresh full sweep of the big disc.
    let big_sectors: u32 = 2000;
    let mut big_reader = MockReader {
        total_sectors: big_sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let big_disc = make_test_disc(big_sectors, "BIG");
    let opts_resume = SweepOptions {
        resume: true,
        ..opts0
    };
    let result = freemkv_engine::sweep(&big_disc, &mut big_reader, &iso_path, &opts_resume)
        .expect("resume sweep on mismatched mapfile");

    assert_eq!(
        result.bytes_total,
        big_sectors as u64 * 2048,
        "fresh sweep must be sized to the real (big) disc"
    );
    assert_eq!(
        result.bytes_good,
        big_sectors as u64 * 2048,
        "the whole big disc (incl. the tail beyond the stale mapfile) must be swept"
    );
    assert_eq!(
        Mapfile::load(&mf).unwrap().total_size(),
        big_sectors as u64 * 2048,
        "mapfile must be re-created at the real disc size, not the stale one"
    );
}

// Resume against a mapfile with prior progress but a missing/zero-length ISO must DOWNGRADE to
// a fresh full sweep (else Finished ranges go unread).
#[test]
fn sweep_resume_downgrades_on_zero_iso_with_progress_mapfile() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("zeroed.iso");

    let sectors: u32 = 500;
    let total_bytes = sectors as u64 * 2048;
    let disc = make_test_disc(sectors, "ZEROED");

    // First sweep: clean disc → ISO fully written, mapfile all-Finished.
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts0 = SweepOptions {
        decrypt: false,
        resume: false,
        batch_sectors: None,
        skip_on_error: true,
        progress: None,
        halt: None,
        keys: None,
    };
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts0).expect("initial clean sweep");
    let mf = disc.mapfile_for(&iso_path);
    let loaded = Mapfile::load(&mf).unwrap();
    assert_eq!(
        loaded.stats().bytes_pending,
        0,
        "precondition: a clean sweep leaves no pending (all Finished) ranges"
    );

    // Truncate the ISO to zero length while the progress-claiming mapfile
    // survives — exactly the inconsistent-resume case.
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&iso_path)
        .expect("truncate ISO to zero");
    assert_eq!(
        std::fs::metadata(&iso_path).unwrap().len(),
        0,
        "precondition: ISO is zero-length"
    );

    // Resume sweep: must downgrade to a fresh FULL sweep, re-reading every
    // range (including the formerly-Finished ones).
    let mut reader2 = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts_resume = SweepOptions {
        resume: true,
        ..opts0
    };
    let result = freemkv_engine::sweep(&disc, &mut reader2, &iso_path, &opts_resume)
        .expect("resume sweep on zero-length ISO");

    // A holed resume would re-read nothing (no NonTried ranges) → bytes_good
    // == 0 and a zero ISO. The downgrade re-reads the whole disc.
    assert_eq!(
        result.bytes_good, total_bytes,
        "downgrade must re-read the whole disc, not skip Finished ranges"
    );
    assert_eq!(
        std::fs::metadata(&iso_path).unwrap().len(),
        total_bytes,
        "ISO must be re-sized + fully written, not left zero/holed"
    );

    // The ISO must hold the swept data at every LBA — proof the
    // formerly-Finished head range was re-read, not left as a hole.
    let iso = std::fs::read(&iso_path).unwrap();
    assert_lba_stamped(&iso, 0..sectors);
}

// A resume against a CORRUPT/unparseable mapfile must DOWNGRADE to a fresh full sweep, not
// proceed with resume=true (which would silently skip ranges).
#[test]
fn sweep_resume_downgrades_on_corrupt_mapfile() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("corrupt.iso");

    let sectors: u32 = 500;
    let total_bytes = sectors as u64 * 2048;
    let disc = make_test_disc(sectors, "CORRUPT");
    let mf = disc.mapfile_for(&iso_path);

    // Write a non-empty ISO so the zero-length-ISO guard is NOT what triggers
    // the downgrade — we want the corrupt-mapfile path specifically.
    std::fs::write(&iso_path, vec![0u8; total_bytes as usize]).unwrap();
    // Plant a corrupt mapfile: garbage bytes that Mapfile::load can't parse.
    std::fs::write(&mf, b"this is not a valid ddrescue mapfile\nxxxx\n").unwrap();
    assert!(
        Mapfile::load(&mf).is_err(),
        "precondition: the planted mapfile must be unparseable"
    );

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = SweepOptions {
        decrypt: false,
        resume: true,
        batch_sectors: None,
        skip_on_error: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts)
        .expect("resume sweep on corrupt mapfile");

    // The downgrade must re-sweep the whole disc from a fresh mapfile.
    assert_eq!(
        result.bytes_good, total_bytes,
        "corrupt-mapfile resume must downgrade to a fresh full sweep"
    );
    let reloaded =
        Mapfile::load(&mf).expect("a valid mapfile must have been written by the fresh sweep");
    assert_eq!(
        reloaded.total_size(),
        total_bytes,
        "mapfile must be re-created at the real disc size"
    );
    assert_eq!(
        reloaded.stats().bytes_pending,
        0,
        "the fresh sweep must leave all ranges Finished"
    );
}

// A fresh (non-resume) sweep MUST abort if the stale mapfile cannot be removed, rather than
// inheriting its old Finished ranges (silent hole).
#[test]
fn sweep_fresh_aborts_when_stale_mapfile_unremovable() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("blocked.iso");

    let sectors: u32 = 500;
    let disc = make_test_disc(sectors, "BLOCKED");
    let mf = disc.mapfile_for(&iso_path);
    // Put a non-empty directory where the mapfile would live.
    std::fs::create_dir_all(&mf).unwrap();
    std::fs::write(mf.join("occupant"), b"x").unwrap();

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = SweepOptions {
        decrypt: false,
        resume: false,
        batch_sectors: None,
        skip_on_error: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts);
    assert!(
        result.is_err(),
        "fresh sweep must abort when the stale mapfile cannot be removed"
    );
}

// The removal failure itself must abort: a loadable stale mapfile that cannot be deleted
// (read-only directory) must not be loaded and inherited by the fresh sweep. Unix-only;
// skipped when permission bits do not bind (running as root).
#[cfg(unix)]
#[test]
fn sweep_fresh_refuses_to_inherit_a_stale_mapfile_it_cannot_remove() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("ro");
    std::fs::create_dir(&dir).unwrap();
    let iso_path = dir.join("stale.iso");
    let sectors: u32 = 64;
    let disc = make_test_disc(sectors, "STALE");
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, sectors as u64 * 2048, "test").unwrap();
        mf.record(0, sectors as u64 * 2048, SectorStatus::Finished)
            .unwrap();
        mf.flush().unwrap();
    }
    let sentinel = vec![0x55u8; sectors as usize * 2048];
    std::fs::write(&iso_path, &sentinel).unwrap();
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let _restore = Restore(dir.clone());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(dir.join("probe"), b"x").is_ok() {
        eprintln!("skipped: directory permissions do not bind (root?)");
        return;
    }

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let r = freemkv_engine::sweep(
        &disc,
        &mut reader,
        &iso_path,
        &plain_sweep_opts(false, true),
    );
    let img = std::fs::read(&iso_path).unwrap();
    assert!(
        r.is_err(),
        "a stale mapfile that cannot be removed must abort the fresh sweep"
    );
    assert!(
        img == sentinel,
        "the image must be untouched: not truncated, recreated or swept into"
    );
}

#[cfg(unix)]
struct CleanupGuard(std::path::PathBuf);
#[cfg(unix)]
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// A full-good sweep to `/dev/null` (see the `/dev/null` note at
// `sweep_to_dev_null_real`; unix-only).
#[cfg(unix)]
#[test]
fn sweep_dev_null_full_good() {
    let sectors: u32 = 2000;
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let disc = make_test_disc(sectors, &unique_title("T3"));
    let _cleanup = CleanupGuard(disc.mapfile_for(std::path::Path::new("/dev/null")));
    let opts = CopyOptions {
        decrypt: false,
        multipass: false,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, std::path::Path::new("/dev/null"), &opts);
    assert!(
        result.is_ok(),
        "full-good sweep to /dev/null should succeed: {:?}",
        result.err()
    );
    let r = result.unwrap();
    assert!(r.complete, "should be complete");
    assert_eq!(r.bytes_good, sectors as u64 * 2048);
}

// Finding #6: on resume, copy() must NOT abandon the un-swept NonTried tail when retryable
// (NonTrimmed) bytes also remain; it must route to a resume sweep first.
#[test]
fn resume_sweeps_nontried_tail_even_with_retryable_present() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    // Reader that records every LBA it is asked to read.
    struct TrackingReader {
        total_sectors: u32,
        reads: Arc<Mutex<HashSet<u32>>>,
    }
    impl libfreemkv::sector::SectorSource for TrackingReader {
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> libfreemkv::error::Result<usize> {
            {
                let mut r = self.reads.lock().unwrap();
                for i in 0..count as u32 {
                    r.insert(lba + i);
                }
            }
            let n = count as usize * 2048;
            buf[..n].fill(0xAA);
            Ok(n)
        }
        fn capacity_sectors(&self) -> u32 {
            self.total_sectors
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("test.iso");
    let sectors: u32 = 200;
    let disc = make_test_disc(sectors, "T6Tail");

    // Pre-build a mapfile covering the whole disc: [0..100) Finished,
    // [100..150) NonTrimmed (retryable), [150..200) NonTried (un-swept tail).
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, sectors as u64 * 2048, "test").unwrap();
        mf.record(0, 100 * 2048, SectorStatus::Finished).unwrap();
        mf.record(100 * 2048, 50 * 2048, SectorStatus::NonTrimmed)
            .unwrap();
        // [150..200) stays NonTried from create()'s initial region.
        mf.flush().unwrap();

        // Sanity on the constructed state.
        let st = mf.stats();
        assert!(st.bytes_nontried > 0, "must have a NonTried tail");
        assert!(st.bytes_retryable > 0, "must have retryable bytes too");
        assert_eq!(mf.total_size(), sectors as u64 * 2048);
    }
    // The ISO file must exist for the sweep to write into.
    std::fs::write(&iso_path, vec![0u8; sectors as usize * 2048]).unwrap();

    let reads = Arc::new(Mutex::new(HashSet::new()));
    let mut reader = TrackingReader {
        total_sectors: sectors,
        reads: reads.clone(),
    };
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts);
    assert!(result.is_ok(), "resume copy failed: {:?}", result.err());

    // The un-swept tail [150..200) MUST have been read by the resume sweep —
    // ALL of it. `.any()` here accepted one sector of fifty, which is the
    // shape of a resume that starts the tail and stops.
    let got = reads.lock().unwrap();
    let missed: Vec<u32> = (150u32..200).filter(|lba| !got.contains(lba)).collect();
    assert!(
        missed.is_empty(),
        "resume must sweep the WHOLE NonTried tail; these sectors were never read: {missed:?}"
    );
    // And it must not have re-read the Finished prefix.
    let refetched: Vec<u32> = (0u32..100).filter(|lba| got.contains(lba)).collect();
    assert!(
        refetched.is_empty(),
        "the Finished prefix must not be re-read on a resume: {refetched:?}"
    );
}

// Regression (rc.6): a PLAIN (non-`--multipass`) copy interrupted by Ctrl-C must RESUME on
// re-issue, not restart from sector 0 (CLI promises this).
#[test]
fn plain_copy_resumes_nontried_tail_after_interrupt() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    // Reader that records every LBA it is asked to read.
    struct TrackingReader {
        total_sectors: u32,
        reads: Arc<Mutex<HashSet<u32>>>,
    }
    impl libfreemkv::sector::SectorSource for TrackingReader {
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> libfreemkv::error::Result<usize> {
            {
                let mut r = self.reads.lock().unwrap();
                for i in 0..count as u32 {
                    r.insert(lba + i);
                }
            }
            let n = count as usize * 2048;
            buf[..n].fill(0xAA);
            Ok(n)
        }
        fn capacity_sectors(&self) -> u32 {
            self.total_sectors
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("test.iso");
    let sectors: u32 = 200;
    let disc = make_test_disc(sectors, "PlainResume");

    // Pre-build a mapfile mimicking an interrupted plain sweep:
    //   [0..100)   Finished  (already written before Ctrl-C)
    //   [100..200) NonTried  (un-swept tail)
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, sectors as u64 * 2048, "test").unwrap();
        mf.record(0, 100 * 2048, SectorStatus::Finished).unwrap();
        // [100..200) stays NonTried from create()'s initial region.
        mf.flush().unwrap();

        let st = mf.stats();
        assert!(st.bytes_nontried > 0, "must have a NonTried tail");
        assert_eq!(st.bytes_retryable, 0, "plain interrupt leaves no retryable");
        assert_eq!(mf.total_size(), sectors as u64 * 2048);
    }
    // The ISO file must already exist (it was being written before the
    // interrupt) so the resume opens it rather than recreating it.
    let mut prior = vec![0u8; sectors as usize * 2048];
    prior[..100 * 2048].fill(0x55);
    std::fs::write(&iso_path, prior).unwrap();

    let reads = Arc::new(Mutex::new(HashSet::new()));
    let mut reader = TrackingReader {
        total_sectors: sectors,
        reads: reads.clone(),
    };
    // PLAIN copy — multipass: false. This is the path the bug broke.
    let opts = CopyOptions {
        decrypt: false,
        multipass: false,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts);
    assert!(
        result.is_ok(),
        "plain resume copy failed: {:?}",
        result.err()
    );

    let got = reads.lock().unwrap();
    // The NonTried tail [100..200) MUST have been read by the resume sweep.
    let tail_unread: Vec<u32> = (100u32..200).filter(|lba| !got.contains(lba)).collect();
    assert!(
        tail_unread.is_empty(),
        "plain copy must resume-sweep the whole NonTried tail; never read: {tail_unread:?}"
    );
    // The Finished prefix [0..100) must NOT be re-read — that would mean a
    // restart-from-zero (the bug), not a resume.
    let prefix_reread = (0u32..100).any(|lba| got.contains(&lba));
    assert!(
        !prefix_reread,
        "plain copy must NOT re-read the already-Finished prefix (it restarted from sector 0)"
    );

    // The mapfile must now be fully Finished (disc fully swept on resume).
    let reloaded = Mapfile::load(&mf_path).unwrap();
    assert_eq!(
        reloaded.stats().bytes_nontried,
        0,
        "resume sweep must clear the NonTried tail"
    );

    // The bytes must land too: the tail carries the reader's data, the
    // already-Finished prefix keeps what the interrupted run left there.
    let img = std::fs::read(&iso_path).unwrap();
    assert_eq!(img.len(), sectors as usize * 2048);
    assert!(
        img[100 * 2048..].iter().all(|&b| b == 0xAA),
        "the resumed tail must hold the data the sweep read"
    );
    assert!(
        img[..100 * 2048].iter().all(|&b| b == 0x55),
        "the Finished prefix must be left untouched"
    );
}

#[test]
fn a_second_copy_pass_clears_the_damage_a_sweep_left() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("test.iso");
    let sectors: u32 = 500;
    let bad: std::collections::HashSet<u32> = [100u32, 200, 300].into_iter().collect();
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: bad.clone(),
    };
    let disc = make_test_disc(sectors, "T4");

    let sweep_opts = CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let sweep_result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &sweep_opts)
        .expect("a sweep over bad sectors is a result, not an Err");
    // Without this the second pass could "complete" a rip that never had damage.
    assert!(
        !sweep_result.complete,
        "three dead sectors must leave the first pass incomplete"
    );
    assert!(
        sweep_result.bytes_unreadable + sweep_result.bytes_pending > 0,
        "the first pass must leave damage for the second to clear"
    );

    let mut reader2 = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let patch_opts = CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };
    let patch_result = freemkv_engine::copy(&disc, &mut reader2, &iso_path, &patch_opts);
    assert!(
        patch_result.is_ok(),
        "patch should succeed: {:?}",
        patch_result.err()
    );
    let pr = patch_result.unwrap();
    assert!(
        pr.complete,
        "patch should complete: bytes_pending={}",
        pr.bytes_pending
    );
    assert_eq!(pr.bytes_unreadable, 0);
    assert_eq!(pr.bytes_good, sectors as u64 * 2048);
    // The recovered sectors must hold their own data, not the sweep's zero fill.
    let img = std::fs::read(&iso_path).unwrap();
    assert_lba_stamped(&img, 0..sectors);
}

// A patch pass to the `/dev/null` sink shares one mapfile with the prior
// sweep and recovers what it could not. `/dev/null` is a POSIX character
// device (ENODEV from `set_len`); unix-only, no Windows equivalent.
#[cfg(unix)]
#[test]
fn patch_dev_null_direct() {
    let dev_null = std::path::Path::new("/dev/null");
    let sectors: u32 = 500;
    let bad: std::collections::HashSet<u32> = [100u32, 200, 300].into_iter().collect();
    let disc = make_test_disc(sectors, &unique_title("T5"));
    // Own the shared temp mapfile path for the whole test: removed up front so
    // a leftover from an earlier run cannot be resumed, and on the way out so
    // this run leaves nothing behind.
    let map_path = disc.mapfile_for(dev_null);
    let _ = std::fs::remove_file(&map_path);
    let _cleanup = CleanupGuard(map_path.clone());

    let opts = || CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };

    // Pass 1: three dead sectors, so the sweep leaves real damage behind.
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: bad.clone(),
    };
    let sweep = freemkv_engine::copy(&disc, &mut reader, dev_null, &opts())
        .expect("a sweep to /dev/null must not fail with ENODEV");
    assert!(
        !sweep.complete,
        "three dead sectors must leave the sweep incomplete"
    );
    assert!(
        sweep.bytes_unreadable + sweep.bytes_pending > 0,
        "the damage must reach the mapfile, or the patch below has nothing to do"
    );
    assert!(
        map_path.exists(),
        "a /dev/null destination still gets a mapfile, at {}",
        map_path.display()
    );

    // Pass 2: the same disc on a drive that can now read everything. The patch
    // resumes from that mapfile and must clear the damage.
    let mut reader2 = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let patched = freemkv_engine::copy(&disc, &mut reader2, dev_null, &opts())
        .expect("a patch pass to /dev/null must not fail");
    assert!(
        patched.complete,
        "a healthy re-read must clear the damage: pending={} unreadable={}",
        patched.bytes_pending, patched.bytes_unreadable
    );
    assert_eq!(patched.bytes_unreadable, 0);
    assert_eq!(patched.bytes_total, sectors as u64 * 2048);
}

// Synthetic regression for the 0.18 SweepSink + Pipeline migration: ~100 batches of clean
// reads, all bytes land in the ISO, consumer stats match.
#[test]
fn sweep_pipeline_full_good_100_batches() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("test.iso");
    // 6000 sectors / 60-sector default batch = exactly 100
    // produce/consume cycles through the pipeline.
    let sectors: u32 = 6000;
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let disc = make_test_disc(sectors, "TPipeline100");
    let opts = CopyOptions {
        decrypt: false,
        multipass: false,
        progress: None,
        halt: None,
        keys: None,
    };
    let result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts);
    let r = result.expect("100-batch clean sweep should succeed");
    assert!(r.complete, "complete=true expected");
    assert!(!r.halted, "halted=false expected");
    assert_eq!(
        r.bytes_good,
        sectors as u64 * 2048,
        "all sectors must be marked good after a 100% clean sweep"
    );
    assert_eq!(
        r.bytes_pending, 0,
        "no pending bytes expected after a clean sweep"
    );
    // The ISO file must end up the right size — the consumer
    // wrote everything before fsync.
    let meta = std::fs::metadata(&iso_path).unwrap();
    assert_eq!(meta.len(), sectors as u64 * 2048);
}

// copy() dispatch with covers_disc=true, retryable=0, nontried>0 must route
// to sweep_internal(resume=true) so NonTried ranges are read, not abandoned.
#[test]
fn copy_dispatch_routes_to_sweep_when_nontried_gt_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("test.iso");
    let sectors: u32 = 200;
    let disc = make_test_disc(sectors, "DispatchNonTried");
    let disc_size = sectors as u64 * 2048;

    // Mapfile covers the disc: [0, half_bytes) Finished, [half_bytes,
    // disc_size) NonTried — gives covers_disc=true, bytes_retryable=0, bytes_nontried>0.
    let mf_path = disc.mapfile_for(&iso_path);
    let half_bytes = disc_size / 2;
    {
        let mut map = Mapfile::create(&mf_path, disc_size, "test").expect("create mapfile");
        map.record(0, half_bytes, SectorStatus::Finished)
            .expect("record Finished");
        map.flush().expect("flush");
    }

    // Pre-size the ISO to the full disc so resume-sweep can open it and
    // write NonTried regions at their offsets (len > 0 selects the
    // resume-open branch; full pre-size avoids short-seek writes past EOF).
    {
        let f = std::fs::File::create(&iso_path).expect("create iso");
        f.set_len(disc_size).expect("pre-size iso");
    }

    // All sectors are readable in this reader.
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };

    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    };

    let result = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts);
    assert!(
        result.is_ok(),
        "copy with nontried>0 should succeed: {:?}",
        result.err()
    );
    let r = result.unwrap();
    // The sweep must have read the NonTried half — bytes_good should be
    // the whole disc, not just the already-Finished half.
    assert_eq!(
        r.bytes_good, disc_size,
        "all sectors must be good after resume sweep reads the NonTried half \
         (before fix: terminal returned with bytes_good={}, skipping {} NonTried bytes)",
        half_bytes, half_bytes
    );
    // The NonTried half must hold the data at its own LBAs.
    let img = std::fs::read(&iso_path).unwrap();
    assert_lba_stamped(&img, sectors / 2..sectors);
}

// `copy()`'s "already complete, don't re-read a finished ISO" shortcut must verify the ISO is
// still THERE, not trust the mapfile alone (else deleting the ISO still reports success).
#[test]
fn complete_mapfile_with_a_missing_iso_re_reads_instead_of_claiming_success() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("vanished.iso");
    let sectors: u32 = 200;
    let disc = make_test_disc(sectors, "Vanished");
    let disc_size = sectors as u64 * 2048;

    // A mapfile from a rip that genuinely finished: every byte Finished.
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, disc_size, "test").unwrap();
        mf.record(0, disc_size, SectorStatus::Finished).unwrap();
        mf.flush().unwrap();
    }
    // ...but the ISO it describes is gone.
    assert!(!iso_path.exists(), "fixture: the ISO must be absent");

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        ..Default::default()
    };
    let r = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts).unwrap();

    // The claim and the artifact have to agree. Asserting on bytes_good alone
    // would pass on the broken behaviour, which reports a full disc of good
    // bytes precisely because it skipped the work.
    assert!(
        iso_path.exists(),
        "copy() reported success from a Finished mapfile but wrote no ISO"
    );
    assert_eq!(
        std::fs::metadata(&iso_path).unwrap().len(),
        disc_size,
        "the re-read ISO must be the full disc, not a stub"
    );
    assert_eq!(r.bytes_good, disc_size);
}

// A resume against a SHORT (non-zero but truncated) ISO must re-read, not leave a hole; the
// inconsistent-resume guard only ever tested zero length.
#[test]
fn resume_against_a_truncated_iso_re_reads_instead_of_leaving_a_hole() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("short.iso");
    let sectors: u32 = 200;
    let disc = make_test_disc(sectors, "Short");
    let disc_size = sectors as u64 * 2048;

    // The mapfile says the first half is already written and the rest is
    // un-swept.
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, disc_size, "test").unwrap();
        mf.record(0, 100 * 2048, SectorStatus::Finished).unwrap();
        mf.flush().unwrap();
    }
    // ...but the ISO on disk is far shorter than the Finished prefix claims.
    // Non-zero, so the old `iso_len == 0` guard did not fire.
    std::fs::write(&iso_path, vec![0xAAu8; 10 * 2048]).unwrap();

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        ..Default::default()
    };
    let r = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts).unwrap();

    // Assert CONTENT, not length: writing the NonTried tail extends the file
    // to full size regardless, so a length check would pass even if sectors
    // 10..100 were marked Finished but never actually written (zero-fill hole).
    let img = std::fs::read(&iso_path).unwrap();
    assert_eq!(img.len() as u64, disc_size, "ISO must be full length");
    let first_hole = img.iter().position(|&b| b == 0);
    assert_eq!(
        first_hole, None,
        "hole at byte {:?}: a Finished range past the truncation point was \
         never re-read, so it stayed zero in an image the mapfile calls good",
        first_hole
    );
    assert_lba_stamped(&img, 10..sectors);
    assert_eq!(r.bytes_good, disc_size);
}

// A resumed sweep that clears the NonTried tail but leaves pre-existing
// Unreadable bytes must NOT report `complete: true` — a lossy rip reported
// finished is the silent-loss shape this crate exists to prevent.
#[test]
fn resume_with_pre_existing_unreadable_is_not_complete() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("lossy.iso");
    let sectors: u32 = 200;
    let disc = make_test_disc(sectors, "Lossy");

    // [0..100)   Finished
    // [100..150) Unreadable  (permanently lost on a previous run)
    // [150..200) NonTried    (tail this resume will clear)
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, sectors as u64 * 2048, "test").unwrap();
        mf.record(0, 100 * 2048, SectorStatus::Finished).unwrap();
        mf.record(100 * 2048, 50 * 2048, SectorStatus::Unreadable)
            .unwrap();
        mf.flush().unwrap();
    }
    // The ISO must already exist at full length: sweep's inconsistent-resume
    // guard forces a FRESH sweep (dropping the mapfile) when the mapfile
    // claims progress but the ISO is missing or zero-length.
    std::fs::write(&iso_path, vec![0u8; sectors as usize * 2048]).unwrap();

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        ..Default::default()
    };
    let r = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts).unwrap();

    assert!(
        r.bytes_unreadable > 0,
        "fixture must retain the Unreadable range (got {})",
        r.bytes_unreadable
    );
    assert_eq!(r.bytes_pending, 0, "the NonTried tail should be swept");
    assert!(
        !r.complete,
        "complete must be false while {} bytes are permanently unreadable",
        r.bytes_unreadable
    );
}

// A front-end that asks to cancel must stop the patch chain at the next
// inter-read check, not after all per-handler budgets run out. The tick
// polls `should_cancel()`; it used to discard the answer.
#[test]
fn cancelling_reporter_stops_the_patch_chain_promptly() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingReader {
        total_sectors: u32,
        bad: std::collections::HashSet<u32>,
        reads: Arc<AtomicUsize>,
        served: Arc<AtomicUsize>,
    }
    impl libfreemkv::sector::SectorSource for CountingReader {
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> libfreemkv::error::Result<usize> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            for i in 0..count {
                if self.bad.contains(&(lba + i as u32)) {
                    return Err(libfreemkv::error::Error::DiscRead {
                        sector: (lba + i as u32) as u64,
                        status: Some(0x02),
                        sense: Some(libfreemkv::ScsiSense {
                            sense_key: 0x02,
                            asc: 0x04,
                            ascq: 0x3E,
                        }),
                    });
                }
            }
            let n = count as usize * 2048;
            buf[..n].fill(0xAA);
            self.served.fetch_add(n, Ordering::Relaxed);
            Ok(n)
        }
        fn capacity_sectors(&self) -> u32 {
            self.total_sectors
        }
    }

    // A front end that stops on the very first tick, through the pass's halt flag.
    struct CancelNow(Arc<std::sync::atomic::AtomicBool>);
    impl libfreemkv::Events for CancelNow {
        fn event(&self, e: &libfreemkv::Event<'_>) {
            if let libfreemkv::Event::Pass(_) = e {
                self.0.store(true, Ordering::Relaxed);
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("cancel.iso");
    let sectors: u32 = 500;
    let bad: std::collections::HashSet<u32> = (100u32..160).collect();
    let disc = make_test_disc(sectors, "Cancel");

    // Pass 1: lay down a mapfile with a real bad range.
    {
        let mut reader = MockReader {
            total_sectors: sectors,
            bad_sectors: bad.clone(),
        };
        let opts = CopyOptions {
            decrypt: false,
            multipass: true,
            ..Default::default()
        };
        freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts).unwrap();
    }

    // Pass N: patch that bad range with a reporter that cancels immediately.
    let reads = Arc::new(AtomicUsize::new(0));
    let served = Arc::new(AtomicUsize::new(0));
    let mut reader = CountingReader {
        total_sectors: sectors,
        bad: bad.clone(),
        reads: Arc::clone(&reads),
        served: Arc::clone(&served),
    };
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reporter = CancelNow(stop.clone());
    let popts = freemkv_engine::PatchOptions::for_patch_pass(false, Some(&reporter), Some(stop));
    let out = freemkv_engine::patch(&disc, &mut reader, &iso_path, &popts).unwrap();

    let n = reads.load(Ordering::Relaxed);
    assert!(out.halted, "a cancelling reporter must halt the pass");
    // The first read ticks at once and the reporter cancels there, so the
    // handler's next inter-read check must end the chain: exactly one read.
    assert_eq!(
        n, 1,
        "cancel must stop the handler chain at the next inter-read check; \
         took {n} reads (a cancel honoured only between handlers or after the \
         whole chain costs a handler's stall streak or more)"
    );

    // Promptness alone was checked above; also verify a cancel doesn't corrupt
    // byte accounting or write the bad range off as unreadable — a halted
    // pass's report drives both scoring and resume, so it must stay honest.
    const TOTAL: u64 = 500 * 2048;
    const BAD: u64 = 60 * 2048; // sectors 100..160
    assert_eq!(
        out.bytes_good + out.bytes_unreadable + out.bytes_pending,
        TOTAL,
        "every byte of the image must be accounted for: good {} + unreadable \
         {} + pending {}",
        out.bytes_good,
        out.bytes_unreadable,
        out.bytes_pending
    );
    assert_eq!(
        out.bytes_unreadable, 0,
        "a patch pass never CONFIRMS loss — the end-of-recovery promotion does, \
         and a cancel must not reach it, or a resume skips those sectors forever"
    );
    assert!(
        out.bytes_pending >= BAD,
        "the {BAD} bad bytes must still be queued for retry after a cancel; \
         got {} pending",
        out.bytes_pending
    );
    // The damage-jump gap around the bad set holds readable sectors, so the
    // one read may land data; the pass must report exactly what was served.
    assert_eq!(
        out.bytes_recovered_this_pass,
        served.load(Ordering::Relaxed) as u64,
        "a halted pass must report exactly the bytes the drive served, no more \
         and no less"
    );

    // And the persisted record has to say the same thing: the mapfile is what
    // a resume reads, and it outlives the `PatchOutcome`.
    let map = freemkv_engine::Mapfile::load(&freemkv_engine::mapfile_path_for(&iso_path))
        .expect("the mapfile must survive a cancel");
    let stats = map.stats();
    assert_eq!(
        (
            stats.bytes_good,
            stats.bytes_unreadable,
            stats.bytes_pending
        ),
        (out.bytes_good, out.bytes_unreadable, out.bytes_pending),
        "the outcome and the mapfile must not disagree about the same pass"
    );
    let retryable: u64 = map
        .ranges_with(&[freemkv_engine::SectorStatus::NonTrimmed])
        .iter()
        .map(|(_, size)| *size)
        .sum();
    assert!(
        retryable >= BAD,
        "the bad range must still be NonTrimmed (retryable) in the mapfile; \
         only {retryable} bytes are"
    );
}

// A mapfile carrying unaligned ranges (e.g. imported from `ddrescue -b 512`)
// must not cause a shifted write: `read_span`'s `lba = pos / SECTOR` would
// else write real bytes at the wrong offset and mark them Finished.
#[test]
fn unaligned_mapfile_ranges_never_produce_unaligned_records() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("unaligned.iso");
    let sectors: u32 = 300;
    let disc = make_test_disc(sectors, "Unaligned");
    let mf_path = disc.mapfile_for(&iso_path);

    {
        let mut mf = Mapfile::create(&mf_path, sectors as u64 * 2048, "test").unwrap();
        mf.record(0, 100 * 2048, SectorStatus::Finished).unwrap();
        // 512-aligned, NOT 2048-aligned — what ddrescue -b 512 produces.
        mf.record(100 * 2048 + 512, 1024, SectorStatus::NonTrimmed)
            .unwrap();
        mf.flush().unwrap();
    }
    std::fs::write(&iso_path, vec![0u8; sectors as usize * 2048]).unwrap();

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let popts = freemkv_engine::PatchOptions::for_patch_pass(false, None, None);
    freemkv_engine::patch(&disc, &mut reader, &iso_path, &popts).unwrap();

    let after = Mapfile::load(&mf_path).unwrap();
    for (pos, size) in after.ranges_with(&[SectorStatus::Finished]) {
        assert_eq!(
            pos % 2048,
            0,
            "Finished record starts at unaligned offset {pos} — a shifted write"
        );
        assert_eq!(size % 2048, 0, "Finished record has sub-sector size {size}");
    }
    // ...and the unaligned range must actually have been PROCESSED. The
    // alignment loop above is vacuously satisfied by the pre-existing aligned
    // prefix, so without this the test passed even if patch touched nothing.
    let recovered = after.ranges_with(&[SectorStatus::Finished]);
    assert!(
        recovered
            .iter()
            .any(|&(pos, size)| pos <= 100 * 2048 + 512 && pos + size >= 100 * 2048 + 512 + 1024),
        "the unaligned NonTrimmed range was never recovered — the alignment \
         assertions above only saw the pre-existing prefix: {recovered:?}"
    );
    // And the payload landed at the SNAPPED offset, not the raw byte offset:
    // a shifted write keeps the record aligned while putting bytes at 205312.
    // Sector 100 is stamped with its LBA; the neighbours must be untouched.
    let img = std::fs::read(&iso_path).unwrap();
    assert_lba_stamped(&img, 100..101);
    assert!(
        img[101 * 2048..102 * 2048].iter().all(|&b| b == 0),
        "sector 101 was written: the payload spilled past the snapped sector"
    );
}

// A disc reporting itself encrypted but with NO resolved cipher state (aacs: None, css: None)
// must be REFUSED, not written out as ciphertext.
#[test]
fn encrypted_disc_with_no_cipher_state_is_refused_not_written_as_ciphertext() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("cipher.iso");
    let sectors: u32 = 300;
    let mut disc = make_test_disc(sectors, "NoCipherState");
    disc.encrypted = true;
    disc.aacs = None;
    disc.css = None;

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = CopyOptions {
        decrypt: true,
        multipass: true,
        ..Default::default()
    };
    let r = freemkv_engine::copy(&disc, &mut reader, &iso_path, &opts);

    assert!(
        matches!(r, Err(libfreemkv::Error::NoDiscKey { .. })),
        "a decrypting copy of an encrypted disc with no usable cipher state \
         must refuse with NoDiscKey, not emit ciphertext at complete:true; got {:?}",
        r.err()
    );
    let wrote = std::fs::metadata(&iso_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wrote, 0, "nothing may be written before the refusal");
}

// A mapfile left by a DIFFERENT disc of the same capacity must not be resumed, or the ISO
// silently splices sectors from two physical discs.
#[test]
fn mapfile_from_a_different_disc_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("swap.iso");
    let sectors: u32 = 300;

    // Disc A and disc B: same capacity, different `Unit_Key_RO.inf` (disc hash, KU §4.4).
    let hash_a = "a".repeat(40);
    let mut disc_a = make_test_disc(sectors, "DiscA");
    disc_a.encrypted = true;
    let mut aacs_a = aacs_v2();
    aacs_a.disc_hash = hash_a.clone();
    disc_a.aacs = Some(aacs_a);
    let mut disc_b = make_test_disc(sectors, "DiscB");
    disc_b.encrypted = true;
    let mut aacs_b = aacs_v2();
    aacs_b.disc_hash = "b".repeat(40);
    disc_b.aacs = Some(aacs_b);

    // A's mapfile, carrying A's identity and a Finished prefix.
    let mf_path = disc_a.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, sectors as u64 * 2048, "test").unwrap();
        mf.set_disc_hash(&hash_a);
        mf.record(0, 200 * 2048, SectorStatus::Finished).unwrap();
        mf.flush().unwrap();
    }
    std::fs::write(&iso_path, vec![0u8; sectors as usize * 2048]).unwrap();

    // Same capacity, so the size gate alone would let this through.
    assert_eq!(disc_a.capacity_bytes, disc_b.capacity_bytes);

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = CopyOptions {
        decrypt: false,
        multipass: true,
        ..Default::default()
    };
    let r = freemkv_engine::copy(&disc_b, &mut reader, &iso_path, &opts);
    assert!(
        matches!(
            r,
            Err(libfreemkv::Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "resuming disc A's mapfile against disc B must be refused as a disc mismatch, got {:?}",
        r.err()
    );

    // The same guard must hold for a DIRECT patch() call: `patch` is half of
    // the exposed sweep/patch pair a front-end drives itself on resume, and
    // it used to trust the loaded mapfile without checking disc identity.
    let patch_opts = freemkv_engine::PatchOptions::for_patch_pass(false, None, None);
    let r = freemkv_engine::patch(&disc_b, &mut reader, &iso_path, &patch_opts);
    assert!(
        matches!(
            r,
            Err(libfreemkv::Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "patch() must refuse disc A's mapfile against disc B exactly as copy() does, got {:?}",
        r.err()
    );
}

// ── Survivors from the full-crate mutation run, killed here ────────────────

// A PLAIN copy must ABORT on the first unreadable sector, not zero-fill and carry on.
#[test]
fn a_plain_copy_aborts_on_the_first_bad_sector_instead_of_holing_the_iso() {
    let sectors: u32 = 1000;
    let bad: std::collections::HashSet<u32> = [320u32].into_iter().collect();
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: bad,
    };
    let disc = make_test_disc(sectors, "PLAIN");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("plain.iso");
    let opts = SweepOptions {
        decrypt: false,
        resume: false,
        batch_sectors: None,
        skip_on_error: false, // plain copy: the first error is fatal
        progress: None,
        halt: None,
        keys: None,
    };

    let err = freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts)
        .expect_err("a plain copy must fail on an unreadable sector");
    assert!(
        matches!(err, libfreemkv::Error::DiscRead { .. }),
        "expected a DiscRead error, got {err:?}"
    );

    // And it must not have recorded damage-jump state: the producer aborted
    // before any NonTrimmed range was written.
    let mf = Mapfile::load(&disc.mapfile_for(&iso_path)).expect("load mapfile");
    assert!(
        mf.ranges_with(&[SectorStatus::NonTrimmed]).is_empty(),
        "a plain copy must not damage-jump; it aborts"
    );
}

// A RESUME must not truncate the image it is resuming into (zeroing bytes the mapfile still
// records Finished). Fills the recovered prefix with a recognisable pattern so truncation is
// visible.
#[test]
fn a_resume_does_not_truncate_the_already_recovered_prefix() {
    const SEC: u64 = libfreemkv::consts::SECTOR_BYTES_U64;
    let sectors: u32 = 400;
    let recovered_sectors: u32 = 100;

    let disc = make_test_disc(sectors, "RESUME");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("resume.iso");

    // A full-length ISO whose recovered prefix is 0xCC, not zeros.
    let total = sectors as u64 * SEC;
    let mut img = vec![0u8; total as usize];
    for b in img
        .iter_mut()
        .take((recovered_sectors as u64 * SEC) as usize)
    {
        *b = 0xCC;
    }
    std::fs::write(&iso_path, &img).unwrap();

    // A mapfile saying the prefix is Finished and the rest is NonTried.
    let mf_path = disc.mapfile_for(&iso_path);
    {
        let mut mf = Mapfile::create(&mf_path, total, "test").expect("create mapfile");
        mf.record(0, recovered_sectors as u64 * SEC, SectorStatus::Finished)
            .expect("record");
        mf.flush().expect("flush");
    }

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = SweepOptions {
        decrypt: false,
        resume: true,
        batch_sectors: None,
        skip_on_error: true,
        progress: None,
        halt: None,
        keys: None,
    };
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts).expect("resume sweep");

    let after = std::fs::read(&iso_path).expect("read iso");
    assert_eq!(after.len() as u64, total, "the ISO was resized");
    assert!(
        after[..(recovered_sectors as u64 * SEC) as usize]
            .iter()
            .all(|&b| b == 0xCC),
        "the already-recovered prefix was overwritten — the resume truncated it"
    );
}

// ─── Instrumented readers for the sweep's drive-facing decisions ────────────
// One thing the sweep did to the DRIVE, in order. Neither lever shows up in
// the ISO/mapfile; order matters ("restored" vs "restored after 16 batches").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriveEvent {
    /// A read, and the `recovery` (in-drive retry) flag it carried.
    Read { ok: bool, recovery: bool },
    /// A `SET CD SPEED`.
    Speed(u16),
}

/// A `MockReader` that records the drive-facing side of the sweep.
struct InstrumentedReader {
    total_sectors: u32,
    bad_sectors: std::collections::HashSet<u32>,
    events: std::sync::Arc<std::sync::Mutex<Vec<DriveEvent>>>,
}

impl libfreemkv::sector::SectorSource for InstrumentedReader {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> libfreemkv::error::Result<usize> {
        for i in 0..count {
            if self.bad_sectors.contains(&(lba + i as u32)) {
                self.events.lock().unwrap().push(DriveEvent::Read {
                    ok: false,
                    recovery,
                });
                return Err(libfreemkv::error::Error::DiscRead {
                    sector: (lba + i as u32) as u64,
                    status: Some(0x02),
                    sense: Some(libfreemkv::ScsiSense {
                        sense_key: 0x02,
                        asc: 0x04,
                        ascq: 0x3E,
                    }),
                });
            }
        }
        self.events
            .lock()
            .unwrap()
            .push(DriveEvent::Read { ok: true, recovery });
        let n = count as usize * 2048;
        buf[..n].fill(0xAA);
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.total_sectors
    }
    fn set_speed(&mut self, kbs: u16) {
        self.events.lock().unwrap().push(DriveEvent::Speed(kbs));
    }
}

/// A clean reader that raises a halt flag once it has served `after` reads, so
/// a test can stop a sweep partway through deterministically.
struct HaltingReader {
    total_sectors: u32,
    reads: u32,
    after: u32,
    halt: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl libfreemkv::sector::SectorSource for HaltingReader {
    fn read_sectors(
        &mut self,
        _lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::error::Result<usize> {
        let n = count as usize * 2048;
        buf[..n].fill(0xAA);
        self.reads += 1;
        if self.reads >= self.after {
            self.halt.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.total_sectors
    }
}

/// A reader that must never be asked for a sector.
struct NoReadsReader {
    total_sectors: u32,
    reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl libfreemkv::sector::SectorSource for NoReadsReader {
    fn read_sectors(
        &mut self,
        _lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::error::Result<usize> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let n = count as usize * 2048;
        buf[..n].fill(0xAA);
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.total_sectors
    }
}

const SEC: u64 = libfreemkv::consts::SECTOR_BYTES_U64;

fn plain_sweep_opts(resume: bool, skip_on_error: bool) -> SweepOptions<'static> {
    SweepOptions {
        decrypt: false,
        resume,
        batch_sectors: None,
        skip_on_error,
        progress: None,
        halt: None,
        keys: None,
    }
}

fn multipass_copy_opts() -> CopyOptions<'static> {
    CopyOptions {
        decrypt: false,
        multipass: true,
        progress: None,
        halt: None,
        keys: None,
    }
}

// A FRESH sweep must truncate an image left over from a previous run, or unreached regions keep
// the old disc's bytes underneath (handed to the muxer as this disc's data).
#[test]
fn a_fresh_sweep_truncates_the_image_left_by_a_previous_run() {
    let sectors: u32 = 400;
    let total = sectors as u64 * SEC;
    let disc = make_test_disc(sectors, "FRESH");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("fresh.iso");

    // The previous disc's image, every byte recognisable.
    std::fs::write(&iso_path, vec![0xFFu8; total as usize]).unwrap();

    let halt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut reader = HaltingReader {
        total_sectors: sectors,
        reads: 0,
        after: 2,
        halt: halt.clone(),
    };
    let opts = SweepOptions {
        resume: false,
        halt: Some(halt.clone()),
        ..plain_sweep_opts(false, true)
    };
    let r = freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts).expect("fresh sweep");
    assert!(
        r.halted,
        "the premise of this test is a region the sweep never reaches — if it \
         ran to completion every byte was rewritten and the assertion below is \
         vacuous"
    );

    let after = std::fs::read(&iso_path).expect("read iso");
    assert_eq!(
        after.len() as u64,
        total,
        "a fresh sweep pre-sizes the image to the disc"
    );
    assert!(
        !after.contains(&0xFF),
        "the previous run's bytes survived a FRESH sweep — they would be muxed \
         as this disc's data"
    );
}

// A resume into a zero-length image must still pre-size it, or a halt leaves it short and the
// NEXT run's guard throws away the mapfile and re-rips.
#[test]
fn a_resume_into_an_empty_image_pre_sizes_it_to_the_disc() {
    let sectors: u32 = 400;
    let total = sectors as u64 * SEC;
    let disc = make_test_disc(sectors, "PRESIZE");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("presize.iso");

    // Zero-length image + an all-NonTried mapfile (claims no progress).
    std::fs::write(&iso_path, b"").unwrap();
    {
        let mf = Mapfile::create(&disc.mapfile_for(&iso_path), total, "test").unwrap();
        drop(mf);
    }

    let halt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut reader = HaltingReader {
        total_sectors: sectors,
        reads: 0,
        after: 2,
        halt: halt.clone(),
    };
    let opts = SweepOptions {
        halt: Some(halt.clone()),
        ..plain_sweep_opts(true, true)
    };
    let r = freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts).expect("resume sweep");
    assert!(r.halted, "the reader was supposed to halt this sweep");

    assert_eq!(
        std::fs::metadata(&iso_path).unwrap().len(),
        total,
        "a halted resume must still leave a full-length image — otherwise the \
         next run discards the mapfile and re-rips the whole disc"
    );
}

// A resume whose image was DELETED must self-heal into a fresh sweep; only `NotFound` should be
// read as "no file yet" (unlike the zero-length-file downgrade test, this one removes the ISO).
#[test]
fn a_resume_whose_image_was_deleted_starts_over_instead_of_erroring() {
    let sectors: u32 = 400;
    let total = sectors as u64 * SEC;
    let disc = make_test_disc(sectors, "GONE");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("gone.iso");

    // A mapfile claiming real progress, and NO image at all.
    {
        let mut mf = Mapfile::create(&disc.mapfile_for(&iso_path), total, "test").unwrap();
        mf.record(0, 100 * SEC, SectorStatus::Finished).unwrap();
        mf.flush().unwrap();
    }
    assert!(!iso_path.exists());

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &plain_sweep_opts(true, true))
        .expect("a resume with no image self-heals into a fresh sweep");

    let mf = Mapfile::load(&disc.mapfile_for(&iso_path)).unwrap();
    assert_eq!(
        mf.stats().bytes_good,
        total,
        "the whole disc was re-read, not just the NonTried tail"
    );
    assert_eq!(std::fs::metadata(&iso_path).unwrap().len(), total);
}

// KU §4.1 (J6): the mapfile holds no key byte and no raw VID, only fingerprints, even from a
// disc whose rip resolved a real unit key and read its VID. The sweep decrypts with that key,
// so the key is demonstrably in play when the mapfile is checked.
#[test]
fn the_mapfile_header_never_carries_the_unit_keys() {
    use libfreemkv::aacs::types::UnitKey;
    use libfreemkv::keys::{KeyRing, KeyScope};
    use libfreemkv::test_util::{BdFile, encrypted_bd_image, unit_key_ro};

    struct Pool([u8; 16]);
    impl libfreemkv::KeySource for Pool {
        fn get_unit_keys(
            &self,
            _ctx: &dyn libfreemkv::keysource::ResolveCtx,
        ) -> libfreemkv::Result<Vec<UnitKey>> {
            Ok(vec![UnitKey::new(1, self.0)])
        }
        fn label(&self) -> &'static str {
            "keydb"
        }
    }

    const KEY: [u8; 16] = [0xAB; 16];
    let uk_ro = unit_key_ro(libfreemkv::aacs::mkb::AacsVersion::V10, &[[0u8; 16]], &[1]);
    let fx = encrypted_bd_image(
        &[BdFile::new("BDMV/STREAM/00001.m2ts", 30, Some(KEY))],
        &uk_ro,
    );
    let sectors = (fx.image.len() / 2048) as u32;
    let mut disc = make_test_disc(sectors, "KEYED");
    disc.format = DiscFormat::BluRay;
    disc.encrypted = true;
    disc.aacs = Some(
        libfreemkv::test_util::aacs_state()
            .uk_ro(uk_ro)
            .volume_id([0x11; 16])
            .build(),
    );
    let mut reader = fx.source();
    let factory: libfreemkv::KeySourceFactory =
        std::sync::Arc::new(|| vec![Box::new(Pool(KEY)) as Box<dyn libfreemkv::KeySource>]);
    let keys = KeyRing::acquire_for_disc(
        &disc,
        &mut reader,
        KeyScope::WholeDisc,
        &factory,
        Default::default(),
        &libfreemkv::Ctx::default(),
    )
    .expect("the pool's key opens the fixture's keyed file")
    .keys;

    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("keyed.iso");
    let opts = SweepOptions {
        decrypt: true,
        keys: Some(keys),
        ..plain_sweep_opts(false, true)
    };
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts).expect("sweep");

    let img = std::fs::read(&iso_path).unwrap();
    let (start, _) = fx.files[0];
    let at = start as usize * 2048;
    assert_ne!(
        img[at..at + 6144],
        fx.image[at..at + 6144],
        "fixture precondition: the key was used (the keyed unit is no longer ciphertext)"
    );

    let text = std::fs::read_to_string(disc.mapfile_for(&iso_path)).unwrap();
    assert!(!text.contains("freemkv-uk"), "{text}");
    for needle in ["ab".repeat(16), "AB".repeat(16), "11".repeat(16)] {
        assert!(!text.contains(&needle), "key/VID bytes on disk: {text}");
    }
    let mf = Mapfile::load(&disc.mapfile_for(&iso_path)).unwrap();
    assert!(mf.legacy_key_fingerprints().is_empty());
}

/// ...and the VID only as its fingerprint.
#[test]
fn the_mapfile_header_carries_only_the_vid_fingerprint() {
    let sectors: u32 = 64;
    let mut disc = make_test_disc(sectors, "UNKEYED");
    let mut aacs = aacs_v2();
    aacs.volume_id = [0x11; 16];
    disc.aacs = Some(aacs);
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("unkeyed.iso");
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let opts = plain_sweep_opts(false, true);
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts).expect("sweep");

    let text = std::fs::read_to_string(disc.mapfile_for(&iso_path)).unwrap();
    assert!(!text.contains("freemkv-vid:"), "{text}");
    assert!(
        !text.contains(&"11".repeat(16)),
        "no raw VID on disk: {text}"
    );
    let mf = Mapfile::load(&disc.mapfile_for(&iso_path)).unwrap();
    assert_eq!(
        mf.vid_fingerprint(),
        Some(freemkv_engine::vid_fingerprint(&[0x11; 16]))
    );
}

// The drive's in-drive retry lever is the INVERSE of skip-on-error: a
// multipass Pass-1 asks for fast-fail reads, a plain copy asks for hard
// retries. Invisible in the ISO/mapfile — it's a flag on a SCSI read.
#[test]
fn the_drive_retry_lever_is_the_inverse_of_skip_on_error() {
    let sectors: u32 = 128;
    let disc = make_test_disc(sectors, "LEVER");
    let tmp = tempfile::tempdir().unwrap();

    for (skip_on_error, want) in [(true, false), (false, true)] {
        let events: std::sync::Arc<std::sync::Mutex<Vec<DriveEvent>>> = Default::default();
        let mut reader = InstrumentedReader {
            total_sectors: sectors,
            bad_sectors: std::collections::HashSet::new(),
            events: events.clone(),
        };
        let iso_path = tmp.path().join(format!("lever-{skip_on_error}.iso"));
        freemkv_engine::sweep(
            &disc,
            &mut reader,
            &iso_path,
            &plain_sweep_opts(false, skip_on_error),
        )
        .expect("sweep");

        let seen: Vec<bool> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                DriveEvent::Read { recovery, .. } => Some(*recovery),
                DriveEvent::Speed(_) => None,
            })
            .collect();
        assert!(!seen.is_empty(), "the sweep read nothing");
        assert!(
            seen.iter().all(|&f| f == want),
            "skip_on_error={skip_on_error} must ask the drive for recovery={want}, \
             saw {seen:?}"
        );
    }
}

// Damage slows the drive down, and 16 consecutive good batches restore maximum speed; a mock
// reader ignores `set_speed`, so no other test noticed.
#[test]
fn damage_drops_the_drive_speed_and_a_clean_run_restores_it() {
    // One-sector batches keep the damage-jump at 1024 sectors, so a clean tail
    // long enough for 16 good batches fits in a small disc.
    let sectors: u32 = 4_000;
    let bad: std::collections::HashSet<u32> = [320u32].into_iter().collect();
    let events: std::sync::Arc<std::sync::Mutex<Vec<DriveEvent>>> = Default::default();
    let mut reader = InstrumentedReader {
        total_sectors: sectors,
        bad_sectors: bad,
        events: events.clone(),
    };
    let disc = make_test_disc(sectors, "SLOW");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("slow.iso");
    freemkv_engine::sweep(
        &disc,
        &mut reader,
        &iso_path,
        &SweepOptions {
            batch_sectors: Some(1),
            ..plain_sweep_opts(false, true)
        },
    )
    .expect("sweep");

    let seen = events.lock().unwrap().clone();
    // The sweep asks for max speed once up front (riplock removal).
    assert_eq!(
        seen.first(),
        Some(&DriveEvent::Speed(0xFFFF)),
        "the sweep starts at full speed"
    );
    let slow_at = seen
        .iter()
        .position(|e| *e == DriveEvent::Speed(0x0000))
        .expect("damage must drop the drive to its minimum read speed");
    let restored_at = slow_at
        + 1
        + seen[slow_at + 1..]
            .iter()
            .position(|e| *e == DriveEvent::Speed(0xFFFF))
            .expect("full speed must be restored once the disc reads cleanly again");

    // Hysteresis is the point: full speed returns only after 16 consecutive
    // GOOD batches. Restoring on the first clean read would oscillate the
    // drive between minimum and maximum across a damaged region.
    let good_between = seen[slow_at + 1..restored_at]
        .iter()
        .filter(|e| matches!(e, DriveEvent::Read { ok: true, .. }))
        .count();
    assert_eq!(
        good_between, 16,
        "the exit threshold is exactly 16 consecutive clean batches; a lower \
         count means the hysteresis was skipped and the drive will oscillate \
         across a damaged region, a higher one means it stayed slow too long"
    );
}

// A finished rip with an intact image is a no-op — no reads, no re-write. Loosening the
// dispatch shortcut's conjunction would re-rip a done disc.
#[test]
fn re_issuing_a_finished_copy_reads_nothing_and_rewrites_nothing() {
    let sectors: u32 = 200;
    let total = sectors as u64 * SEC;
    let disc = make_test_disc(sectors, "DONE");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("done.iso");

    // A complete mapfile and a full-length image with recognisable content.
    std::fs::write(&iso_path, vec![0x5Au8; total as usize]).unwrap();
    {
        let mut mf = Mapfile::create(&disc.mapfile_for(&iso_path), total, "test").unwrap();
        mf.record(0, total, SectorStatus::Finished).unwrap();
        mf.flush().unwrap();
    }

    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reader = NoReadsReader {
        total_sectors: sectors,
        reads: reads.clone(),
    };
    let r = freemkv_engine::copy(&disc, &mut reader, &iso_path, &multipass_copy_opts())
        .expect("a finished copy is a no-op, not an error");

    assert_eq!(
        reads.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "a finished rip must not touch the disc again"
    );
    assert_eq!(r.bytes_good, total);
    assert!(r.complete);
    assert!(
        std::fs::read(&iso_path).unwrap().iter().all(|&b| b == 0x5A),
        "the finished image was re-created and re-swept"
    );
}

// An all-Unreadable disc is terminal — it must not be patched again, or `patch`'s
// `damage_sector_statuses()` (which INCLUDES Unreadable) re-reads ranges the design considers
// permanently lost.
#[test]
fn a_disc_whose_damage_is_all_permanent_is_not_patched_again() {
    let sectors: u32 = 200;
    let total = sectors as u64 * SEC;
    let disc = make_test_disc(sectors, "TERMINAL");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("terminal.iso");

    std::fs::write(&iso_path, vec![0u8; total as usize]).unwrap();
    {
        let mut mf = Mapfile::create(&disc.mapfile_for(&iso_path), total, "test").unwrap();
        mf.record(0, 150 * SEC, SectorStatus::Finished).unwrap();
        mf.record(150 * SEC, 50 * SEC, SectorStatus::Unreadable)
            .unwrap();
        mf.flush().unwrap();
    }

    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reader = NoReadsReader {
        total_sectors: sectors,
        reads: reads.clone(),
    };
    let r = freemkv_engine::copy(&disc, &mut reader, &iso_path, &multipass_copy_opts())
        .expect("a terminal result, not an error");

    assert_eq!(
        reads.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "permanently lost sectors must not be re-read"
    );
    assert_eq!(r.bytes_unreadable, 50 * SEC);
    assert_eq!(r.bytes_good, 150 * SEC);
    assert!(!r.complete, "a lossy rip is never complete");
}

// Retryable bytes are not "no bad bytes", even when pending and unreadable counts happen to be
// equal (`bad_bytes = pending + unreadable`, disjoint counters).
#[test]
fn equal_pending_and_unreadable_counts_still_route_to_a_patch_pass() {
    let sectors: u32 = 200;
    let total = sectors as u64 * SEC;
    let disc = make_test_disc(sectors, "EQUAL");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("equal.iso");

    std::fs::write(&iso_path, vec![0u8; total as usize]).unwrap();
    {
        // 50 sectors Unreadable and 50 NonTrimmed: pending == unreadable, so a
        // subtraction gives zero.
        let mut mf = Mapfile::create(&disc.mapfile_for(&iso_path), total, "test").unwrap();
        mf.record(0, 100 * SEC, SectorStatus::Finished).unwrap();
        mf.record(100 * SEC, 50 * SEC, SectorStatus::Unreadable)
            .unwrap();
        mf.record(150 * SEC, 50 * SEC, SectorStatus::NonTrimmed)
            .unwrap();
        mf.flush().unwrap();
    }
    {
        let mf = Mapfile::load(&disc.mapfile_for(&iso_path)).unwrap();
        let st = mf.stats();
        assert_eq!(
            st.bytes_pending, st.bytes_unreadable,
            "fixture precondition: the two counters must be equal, or the \
             subtraction would not cancel"
        );
        assert!(st.bytes_nontried == 0);
    }

    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    let r =
        freemkv_engine::copy(&disc, &mut reader, &iso_path, &multipass_copy_opts()).expect("copy");

    assert!(
        r.recovered_this_pass > 0,
        "the NonTrimmed range must be handed to a patch pass, not written off"
    );
    assert!(
        r.bytes_good >= 150 * SEC,
        "the recovered range must be counted good, got {}",
        r.bytes_good
    );
}

// A fresh sweep over another disc's leftover mapfile drops it and starts over, rather than
// running the identity check (which only applies on resume).
#[test]
fn a_fresh_sweep_over_a_different_discs_mapfile_starts_over() {
    let sectors: u32 = 128;
    let total = sectors as u64 * SEC;
    let mut disc_a = make_test_disc(sectors, "DISC-A");
    let disc_b = make_test_disc(sectors, "DISC-B");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("swap.iso");

    // Disc A finished here; the mapfile path is the same for both discs.
    assert_eq!(disc_a.mapfile_for(&iso_path), disc_b.mapfile_for(&iso_path));
    {
        let mut reader = MockReader {
            total_sectors: sectors,
            bad_sectors: std::collections::HashSet::new(),
        };
        // A's volume id goes into the mapfile header — that is what makes the
        // leftover mapfile identifiably A's rather than anonymous.
        let mut aacs = aacs_v2();
        aacs.volume_id = [0xAA; 16];
        disc_a.aacs = Some(aacs);
        let a_opts = plain_sweep_opts(false, true);
        freemkv_engine::sweep(&disc_a, &mut reader, &iso_path, &a_opts).expect("disc A sweep");
        let a_map = Mapfile::load(&disc_a.mapfile_for(&iso_path)).unwrap();
        assert!(
            a_map.vid_fingerprint().is_some(),
            "fixture precondition: the leftover mapfile must carry A's identity"
        );
    }

    // Now disc B, fresh. It must drop A's mapfile rather than compare against
    // it.
    let mut reader = MockReader {
        total_sectors: sectors,
        bad_sectors: std::collections::HashSet::new(),
    };
    freemkv_engine::sweep(
        &disc_b,
        &mut reader,
        &iso_path,
        &plain_sweep_opts(false, true),
    )
    .expect("a FRESH sweep must drop the previous disc's mapfile, not refuse");

    let mf = Mapfile::load(&disc_b.mapfile_for(&iso_path)).unwrap();
    assert_eq!(
        mf.vid_fingerprint(),
        None,
        "A's mapfile must have been dropped, not inherited"
    );
    assert_eq!(mf.stats().bytes_good, total);
}

// A DECRYPTING sweep must actually decrypt — no other test in this suite ever ran one (all set
// `decrypt: false`), so the CSS descramble path at the top of `sweep` was unexercised.
#[test]
fn a_decrypting_css_sweep_descrambles_the_scrambled_sectors() {
    /// Deterministic per-sector content, before any descrambling.
    fn plain_sector(lba: u32, scrambled: bool) -> [u8; 2048] {
        let mut s = [0u8; 2048];
        for (i, b) in s.iter_mut().enumerate() {
            *b = (lba as u8)
                .wrapping_mul(7)
                .wrapping_add((i as u8).wrapping_mul(31));
        }
        // A DVD-Video pack: pack header (no stuffing), a video PES at 0x0E whose MPEG-2
        // flags byte (0x14) carries the CSS scramble bits 4-5; 0x14 alone is no evidence.
        s[0x00..0x04].copy_from_slice(&[0x00, 0x00, 0x01, 0xBA]);
        s[4] = 0x44; // '01': a 13818-1 pack (an 11172-1 pack cannot be CSS)
        s[0x0D] = 0xF8;
        s[0x0E..0x12].copy_from_slice(&[0x00, 0x00, 0x01, 0xE0]);
        s[0x14] = if scrambled { 0xB0 } else { 0x80 };
        s
    }

    struct CssReader {
        total_sectors: u32,
    }
    fn is_scrambled_lba(lba: u32) -> bool {
        (32..64).contains(&lba)
    }
    impl libfreemkv::sector::SectorSource for CssReader {
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> libfreemkv::error::Result<usize> {
            for i in 0..count as u32 {
                let s = plain_sector(lba + i, is_scrambled_lba(lba + i));
                let off = i as usize * 2048;
                buf[off..off + 2048].copy_from_slice(&s);
            }
            Ok(count as usize * 2048)
        }
        fn capacity_sectors(&self) -> u32 {
            self.total_sectors
        }
    }

    let sectors: u32 = 96;
    let mut disc = make_test_disc(sectors, "CSSDISC");
    disc.format = DiscFormat::Dvd;
    disc.content_format = ContentFormat::DvdPs;
    disc.encrypted = true;
    disc.css = Some(libfreemkv::css::CssState {
        title_key: [0x11, 0x22, 0x33, 0x44, 0x55],
        crack_span: None,
    });

    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("css.iso");
    let mut reader = CssReader {
        total_sectors: sectors,
    };
    let opts = SweepOptions {
        decrypt: true, // NOT --raw: this rip must produce plaintext
        ..plain_sweep_opts(false, true)
    };
    freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts)
        .expect("a CSS disc with a title key is decryptable");

    let img = std::fs::read(&iso_path).expect("read iso");
    assert_eq!(img.len() as u64, sectors as u64 * SEC);

    let css = disc.css.as_ref().expect("fixture has a CSS state");
    let mut changed = 0usize;
    for lba in 0..sectors {
        let got = &img[(lba as u64 * SEC) as usize..((lba as u64 + 1) * SEC) as usize];
        let raw = plain_sector(lba, is_scrambled_lba(lba));
        if is_scrambled_lba(lba) {
            if got != raw.as_slice() {
                changed += 1;
            }
            // Not merely "different": exactly the library's descramble of the
            // scrambled sector, with the scramble flag bits cleared.
            // The synthetic packs ride the cached title key (no re-crack fires).
            let mut expected = raw;
            libfreemkv::css::descramble_sector(css, &mut expected);
            assert_ne!(
                expected, raw,
                "fixture precondition: descrambling changes it"
            );
            assert_eq!(
                got,
                expected.as_slice(),
                "scrambled sector {lba} is not the plaintext"
            );
            assert_eq!(got[0x14] & 0x30, 0, "sector {lba} keeps its scramble flag");
        } else {
            assert_eq!(
                got,
                raw.as_slice(),
                "clear sector {lba} was altered — a decrypting sweep must pass \
                 unscrambled filesystem/nav sectors through untouched"
            );
        }
    }
    assert_eq!(
        changed, 32,
        "every scrambled sector must have been descrambled on the way to the ISO"
    );
}

// A reader that under-delivers must not have its buffer written to the ISO, or the tail of the
// PREVIOUS block gets recorded `Finished` under the wrong LBA.
#[test]
fn a_short_read_is_a_failed_read_and_never_reaches_the_image() {
    struct ShortAfterFirstBlock {
        total_sectors: u32,
        first_done: bool,
    }
    impl libfreemkv::sector::SectorSource for ShortAfterFirstBlock {
        fn read_sectors(
            &mut self,
            _lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> libfreemkv::error::Result<usize> {
            let want = count as usize * 2048;
            if !self.first_done {
                self.first_done = true;
                buf[..want].fill(0xBB);
                return Ok(want);
            }
            // GOOD status, one sector delivered, the rest of `buf` untouched —
            // i.e. still holding block 0's 0xBB.
            buf[..2048].fill(0x11);
            Ok(2048)
        }
        fn capacity_sectors(&self) -> u32 {
            self.total_sectors
        }
    }

    let sectors: u32 = 64;
    let batch: u16 = 8;
    let disc = make_test_disc(sectors, "SHORTREAD");
    let tmp = tempfile::tempdir().unwrap();
    let iso_path = tmp.path().join("short.iso");
    let mut reader = ShortAfterFirstBlock {
        total_sectors: sectors,
        first_done: false,
    };
    let opts = SweepOptions {
        batch_sectors: Some(batch),
        // Hard-fail mode, so the short read must surface as the sweep's error
        // rather than as a skip. Nothing is retried and the test is fast.
        ..plain_sweep_opts(false, false)
    };

    let err = freemkv_engine::sweep(&disc, &mut reader, &iso_path, &opts)
        .expect_err("a short transfer is a failed read, not a partial success");
    // `sector: 8` is the block the reader short-changed. What matters is
    // that it surfaced as a READ FAILURE at all, not as delivered data.
    assert!(
        matches!(
            err,
            libfreemkv::error::Error::DiscRead {
                sector: 8,
                sense: None,
                ..
            }
        ),
        "the failure must be reported against the block that came up short: {err:?}"
    );

    let good = Mapfile::load(&disc.mapfile_for(&iso_path))
        .expect("the sweep flushes its mapfile before returning the error")
        .stats()
        .bytes_good;
    assert_eq!(
        good,
        batch as u64 * 2048,
        "only the ONE block the reader actually delivered may be recorded good"
    );

    let image = std::fs::read(&iso_path).expect("the partial image is on disk");
    assert!(
        image[batch as usize * 2048..].iter().all(|&b| b != 0xBB),
        "block 0's bytes were written into a later block — this is the silent \
         corruption the guard exists to stop"
    );
}

// Records the LBA of every sector read, each stamped with its own data.
struct RecordingReader {
    lbas: Vec<u32>,
}

impl libfreemkv::sector::SectorSource for RecordingReader {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::error::Result<usize> {
        for i in 0..count as usize {
            let at = lba + i as u32;
            self.lbas.push(at);
            buf[i * 2048..(i + 1) * 2048].fill(lba_byte(at));
        }
        Ok(count as usize * 2048)
    }

    fn capacity_sectors(&self) -> u32 {
        200
    }
}

// Damage recorded and the image gone or cut: the lost part is read again, and what the image
// still holds is kept.
#[test]
fn a_fully_attempted_map_without_its_image_is_read_again() {
    for status in [SectorStatus::Unreadable, SectorStatus::NonTrimmed] {
        for multipass in [true, false] {
            for cut in [false, true] {
                let case = format!("{status:?} multipass={multipass} cut={cut}");
                let tmp = tempfile::tempdir().unwrap();
                let iso = tmp.path().join("gone.iso");
                let disc = make_test_disc(200, "GONE");
                let mut map = Mapfile::create(&disc.mapfile_for(&iso), 200 * SEC, "test").unwrap();
                map.record(0, 150 * SEC, SectorStatus::Finished).unwrap();
                map.record(150 * SEC, 50 * SEC, status).unwrap();
                map.flush().unwrap();
                drop(map);
                if cut {
                    std::fs::write(&iso, vec![0x5Au8; 100 * 2048]).unwrap();
                }
                let mut reader = RecordingReader { lbas: Vec::new() };
                let opts = CopyOptions {
                    decrypt: false,
                    multipass,
                    ..Default::default()
                };
                let res = freemkv_engine::copy(&disc, &mut reader, &iso, &opts)
                    .unwrap_or_else(|e| panic!("{case}: {e:?}"));
                assert_eq!(res.bytes_good, 200 * SEC, "{case}");
                let img = std::fs::read(&iso).unwrap();
                assert_eq!(img.len() as u64, 200 * SEC, "{case}");
                if cut {
                    assert!(reader.lbas.iter().all(|&l| l >= 100), "{case}");
                    assert!(img[..100 * 2048].iter().all(|&b| b == 0x5A), "{case}");
                    assert_lba_stamped(&img, 100..200);
                } else {
                    assert_lba_stamped(&img, 0..200);
                }
            }
        }
    }
}

// A finished map and image of `sectors` beside `disc`'s image path.
fn finished_image(disc: &Disc, iso: &std::path::Path, sectors: u32, done: u32) {
    let total = sectors as u64 * SEC;
    let mut map = Mapfile::create(&disc.mapfile_for(iso), total, "test").unwrap();
    map.record(0, done as u64 * SEC, SectorStatus::Finished)
        .unwrap();
    map.flush().unwrap();
    std::fs::write(iso, vec![0u8; total as usize]).unwrap();
}

#[test]
fn a_copy_over_a_smaller_disc_s_map_reads_the_whole_disc() {
    for multipass in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("small.iso");
        let disc = make_test_disc(200, "SMALLMAP");
        finished_image(&disc, &iso, 100, 100);
        let mut reader = RecordingReader { lbas: Vec::new() };
        let opts = CopyOptions {
            decrypt: false,
            multipass,
            ..Default::default()
        };
        let res = freemkv_engine::copy(&disc, &mut reader, &iso, &opts).expect("copy");
        assert_eq!(res.bytes_good, 200 * SEC);
        let map = Mapfile::load(&disc.mapfile_for(&iso)).unwrap();
        assert_eq!(map.total_size(), 200 * SEC);
        assert_lba_stamped(&std::fs::read(&iso).unwrap(), 0..200);
    }
}

#[test]
fn a_resume_over_a_larger_map_starts_over_at_the_disc_s_size() {
    let tmp = tempfile::tempdir().unwrap();
    let iso = tmp.path().join("large.iso");
    let disc = make_test_disc(200, "LARGEMAP");
    finished_image(&disc, &iso, 300, 100);
    let mut reader = RecordingReader { lbas: Vec::new() };
    freemkv_engine::sweep(&disc, &mut reader, &iso, &plain_sweep_opts(true, true))
        .expect("resume sweep");
    let map = Mapfile::load(&disc.mapfile_for(&iso)).unwrap();
    assert_eq!(map.total_size(), 200 * SEC);
    let img = std::fs::read(&iso).unwrap();
    assert_eq!(img.len() as u64, 200 * SEC);
    assert_lba_stamped(&img, 0..200);
}

// A cut image whose map still has a NonTried tail, as an interrupted repair leaves it: what the
// image holds is kept and only the rest is read.
#[test]
fn a_cut_image_with_an_unread_tail_keeps_what_it_holds() {
    for multipass in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("cut.iso");
        let disc = make_test_disc(200, "CUTTAIL");
        let mut map = Mapfile::create(&disc.mapfile_for(&iso), 200 * SEC, "test").unwrap();
        map.record(0, 150 * SEC, SectorStatus::Finished).unwrap();
        map.flush().unwrap();
        drop(map);
        std::fs::write(&iso, vec![0x5Au8; 100 * 2048]).unwrap();
        let mut reader = RecordingReader { lbas: Vec::new() };
        let opts = CopyOptions {
            decrypt: false,
            multipass,
            ..Default::default()
        };
        let res = freemkv_engine::copy(&disc, &mut reader, &iso, &opts).expect("copy");
        assert_eq!(res.bytes_good, 200 * SEC);
        assert!(reader.lbas.iter().all(|&l| l >= 100), "{multipass}");
        let img = std::fs::read(&iso).unwrap();
        assert_eq!(img.len() as u64, 200 * SEC);
        assert!(img[..100 * 2048].iter().all(|&b| b == 0x5A), "{multipass}");
        assert_lba_stamped(&img, 100..200);
    }
}

// A finished map with a cut image: what the image still holds may have been recovered from a
// damaged disc, so only the lost part is read again.
#[test]
fn a_finished_map_with_a_cut_image_keeps_what_the_image_holds() {
    for multipass in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let iso = tmp.path().join("cut.iso");
        let disc = make_test_disc(200, "CUTDONE");
        finished_image(&disc, &iso, 200, 200);
        std::fs::write(&iso, vec![0x5Au8; 100 * 2048]).unwrap();
        let mut reader = RecordingReader { lbas: Vec::new() };
        let opts = CopyOptions {
            decrypt: false,
            multipass,
            ..Default::default()
        };
        let res = freemkv_engine::copy(&disc, &mut reader, &iso, &opts).expect("copy");
        assert_eq!(res.bytes_good, 200 * SEC);
        assert!(reader.lbas.iter().all(|&l| l >= 100), "{multipass}");
        let img = std::fs::read(&iso).unwrap();
        assert_eq!(img.len() as u64, 200 * SEC);
        assert!(img[..100 * 2048].iter().all(|&b| b == 0x5A), "{multipass}");
        assert_lba_stamped(&img, 100..200);
    }
}
