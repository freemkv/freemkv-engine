//! Integration tests for progress reporting, halt behavior,
//! and the file-backed sector reader round trip.

#[path = "common/disc.rs"]
mod disc;
#[path = "common/fn_reader.rs"]
mod fn_reader;
#[path = "common/ticks.rs"]
mod ticks;

use disc::blank_disc;
use fn_reader::fn_reader;
use freemkv_engine::test_api::{CopyOptions, copy};
use freemkv_engine::{CopyResult, Mapfile, SectorStatus};
use libfreemkv::error::{Error, Result};
use libfreemkv::{DiscTitle, Extent, FileSectorSource, SectorSource};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use ticks::Ticks;

const SECTOR_SIZE: usize = 2048;

// Every sector must be NonTrimmed, and the result must say so. Pending bytes alone also count
// never-attempted (NonTried) ones, so a sweep that stopped early would hide.
fn assert_all_nontrimmed(iso: &std::path::Path, r: &CopyResult, sectors: u32) {
    let total = u64::from(sectors) * SECTOR_SIZE as u64;
    let map = Mapfile::load(&freemkv_engine::mapfile_path_for(iso)).unwrap();
    assert_eq!(
        map.ranges_with(&[SectorStatus::NonTrimmed]),
        vec![(0, total)],
        "every byte must be NonTrimmed"
    );
    assert_eq!(r.bytes_total, total);
    assert_eq!(r.bytes_good, 0);
    assert_eq!(
        r.bytes_unreadable, 0,
        "a pass never marks Unreadable; the multipass loop promotes after its last patch pass"
    );
    assert_eq!(r.bytes_pending, total);
    assert!(!r.complete, "NonTrimmed regions are work for the next pass");
    assert!(!r.halted);
}

// What a drive answers on a damaged disc: CHECK CONDITION, MEDIUM ERROR, L-EC UNCORRECTABLE.
// Not the crate's own `Error::DiscRead`, the signal after classification.
fn medium_error() -> Error {
    Error::ScsiError {
        opcode: libfreemkv::scsi::SCSI_READ_10,
        status: libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION,
        sense: Some(libfreemkv::ScsiSense {
            sense_key: libfreemkv::scsi::SENSE_KEY_MEDIUM_ERROR,
            asc: 0x11,
            ascq: 0x05,
        }),
    }
}

fn dead_disc(_lba: u32, _count: u16, _buf: &mut [u8]) -> Result<()> {
    Err(medium_error())
}

fn multipass_opts() -> CopyOptions<'static> {
    CopyOptions {
        multipass: true,
        ..Default::default()
    }
}

#[test]
fn a_copy_reports_its_progress() {
    let mut reader = fn_reader(64, |_, _, buf| {
        buf.fill(0);
        Ok(())
    });
    let dir = tempfile::tempdir().unwrap();
    let ticks = Ticks::default();
    let opts = CopyOptions {
        progress: Some(&ticks),
        ..Default::default()
    };

    let iso_path = dir.path().join("d.iso");
    let result = copy(&blank_disc(64), &mut reader, &iso_path, &opts).expect("copy ok");

    assert!(result.complete, "copy should be complete");
    let ticks = ticks.0.into_inner().unwrap();
    let last = ticks.last().expect("at least one tick");
    assert!(last.bytes_good_total > 0, "the last tick counts good bytes");
}

// "Promptly" is measured in READS: the sweep polls `halt` at the top of every batch, before the
// read, so no read may follow the one that raised the flag.
#[test]
fn test_halt_aborts_disc_copy_promptly() {
    let sectors: u32 = 60_000; // ~1000 batches at 60 sectors/batch
    let halt_after_reads = 5;

    let halt = Arc::new(AtomicBool::new(false));
    let mut reads = 0;
    let mut reader = fn_reader(sectors, |_, _, buf| {
        reads += 1;
        if reads == halt_after_reads {
            halt.store(true, Ordering::Relaxed);
        }
        buf.fill(0);
        Ok(())
    });
    let dir = tempfile::tempdir().unwrap();
    let iso_path = dir.path().join("d.iso");
    let opts = CopyOptions {
        halt: Some(halt.clone()),
        ..Default::default()
    };
    let r = copy(&blank_disc(sectors), &mut reader, &iso_path, &opts)
        .expect("copy returns Ok with halted=true on halt");

    assert!(r.halted);
    assert!(!r.complete);
    assert_eq!(
        reads, halt_after_reads,
        "halt must be polled before EVERY batch read"
    );
    assert!(
        r.bytes_good < r.bytes_total,
        "a halted sweep cannot have read the whole disc: bytes_good={} bytes_total={}",
        r.bytes_good,
        r.bytes_total
    );
}

#[test]
fn test_file_sector_reader_round_trip() {
    const N_SECTORS: usize = 8;
    // A deterministic pattern that differs between sectors.
    let data: Vec<u8> = (0..(N_SECTORS * SECTOR_SIZE) as u64)
        .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
        .collect();

    let mut tmp = tempfile::NamedTempFile::new().expect("tempfile create");
    tmp.write_all(&data).expect("write data");
    tmp.flush().expect("flush");

    let mut fsr = FileSectorSource::open(tmp.path()).expect("open FileSectorSource");
    assert_eq!(fsr.capacity_sectors(), N_SECTORS as u32);

    let mut buf = vec![0u8; SECTOR_SIZE];
    for (lba, sector) in data.chunks(SECTOR_SIZE).enumerate() {
        let n = fsr.read_sectors(lba as u32, 1, &mut buf, false).unwrap();
        assert_eq!(n, SECTOR_SIZE);
        assert_eq!(buf, sector, "sector {lba} mismatch");
    }

    let mut all = vec![0u8; N_SECTORS * SECTOR_SIZE];
    let n = fsr
        .read_sectors(0, N_SECTORS as u16, &mut all, false)
        .unwrap();
    assert_eq!(n, N_SECTORS * SECTOR_SIZE);
    assert_eq!(all, data, "bulk read mismatch");
}

// A halt ends Pass 1 even while it is skipping forward over damage.
#[test]
fn test_disc_copy_halts_promptly_on_failing_reader() {
    let sectors: u32 = 1024 * 1024; // 2 GB

    let halt = Arc::new(AtomicBool::new(false));
    let mut reads = 0;
    let mut reader = fn_reader(sectors, |_, _, _| {
        reads += 1;
        halt.store(true, Ordering::Relaxed);
        Err(medium_error())
    });
    let dir = tempfile::tempdir().unwrap();
    let iso_path = dir.path().join("d.iso");
    let opts = CopyOptions {
        halt: Some(halt.clone()),
        ..multipass_opts()
    };

    let t0 = Instant::now();
    let r =
        copy(&blank_disc(sectors), &mut reader, &iso_path, &opts).expect("copy returns Ok on halt");
    let elapsed = t0.elapsed();

    assert_eq!(reads, 1, "no read may follow the one that raised halt");
    // The cooldown after a failure (30 s on entry to a damage zone) must itself end on a halt.
    assert!(
        elapsed < Duration::from_secs(10),
        "halt returned in {elapsed:?}; the post-failure cooldown is not being \
         cut short by the halt flag"
    );
    assert!(r.halted);
    assert!(!r.complete);
    assert!(r.bytes_pending > 0, "the halt came before the sweep's end");
}

// Pass 1 reads ECC blocks and never retries a failed one sector by sector: that is Pass N's job.
// It reaches the end of the disc whatever fails.
#[test]
fn test_disc_copy_marks_failed_ecc_blocks_as_nontrimmed() {
    let sectors: u32 = 1024;
    // Single sectors read well; anything longer fails.
    let mut reader = fn_reader(sectors, |lba, count, buf| {
        if count > 1 {
            return Err(medium_error());
        }
        buf.fill(lba as u8);
        Ok(())
    });
    let dir = tempfile::tempdir().unwrap();
    let iso_path = dir.path().join("d.iso");

    let r = copy(
        &blank_disc(sectors),
        &mut reader,
        &iso_path,
        &multipass_opts(),
    )
    .expect("copy returns Ok");
    assert_all_nontrimmed(&iso_path, &r, sectors);
}

// A failed read stays NonTrimmed (pending) through a patch pass, in its result, in the mapfile
// and in its live ticks.
#[test]
fn test_pass2_leaves_failed_reads_as_pending_not_unreadable() {
    let sectors: u32 = 128;
    let disc = blank_disc(sectors);
    let mut reader = fn_reader(sectors, dead_disc);
    let dir = tempfile::tempdir().unwrap();
    let iso_path = dir.path().join("d.iso");

    let pass1 = copy(&disc, &mut reader, &iso_path, &multipass_opts()).expect("pass1 ok");
    assert_all_nontrimmed(&iso_path, &pass1, sectors);

    let ticks = Ticks::default();
    let opts = CopyOptions {
        progress: Some(&ticks),
        ..multipass_opts()
    };
    let pass2 = copy(&disc, &mut reader, &iso_path, &opts).expect("pass2 ok");
    assert_all_nontrimmed(&iso_path, &pass2, sectors);

    let ticks = ticks.0.into_inner().unwrap();
    let last = ticks.last().expect("at least one tick");
    assert_eq!(last.bytes_unreadable_total, 0);
    assert!(last.bytes_pending_total > 0);
    assert_eq!(last.disc_duration_secs, None, "the disc has no titles");
}

// A patch pass locates its damage in the main title.
#[test]
fn test_patch_progress_locates_damage_against_the_main_title() {
    let sectors: u32 = 128;
    let total_bytes = u64::from(sectors) * SECTOR_SIZE as u64;

    let mut disc = blank_disc(sectors);
    disc.titles = vec![DiscTitle {
        duration_secs: 60.0,
        size_bytes: total_bytes,
        extents: vec![Extent {
            start_lba: 0,
            sector_count: sectors,
        }],
        ..DiscTitle::empty()
    }];
    let mut reader = fn_reader(sectors, dead_disc);
    let dir = tempfile::tempdir().unwrap();
    let iso_path = dir.path().join("d.iso");

    // Pass 1 marks the whole disc NonTrimmed: the damage the patch pass then walks.
    copy(&disc, &mut reader, &iso_path, &multipass_opts()).expect("pass1 ok");

    let ticks = Ticks::default();
    let opts = CopyOptions {
        progress: Some(&ticks),
        ..multipass_opts()
    };
    copy(&disc, &mut reader, &iso_path, &opts).expect("pass2 ok");

    // The title covers the whole disc, and every sector of it is damaged.
    let ticks = ticks.0.into_inner().unwrap();
    let last = ticks.last().expect("at least one tick");
    assert_eq!(last.bytes_bad_in_main_title, total_bytes);
    assert!(last.located.num_ranges >= 1);
    assert_eq!(
        last.located.main_at_risk_ms as u64, 60_000,
        "all 60 s of a fully damaged title are at risk"
    );
}

// The zero fill of a skipped block is never counted as recovered: not by any tick, and the ticks
// put those bytes in another bucket.
#[test]
fn live_progress_never_reports_zero_filled_damage_as_good_bytes() {
    let sectors: u32 = 60; // two batches: a skipping sweep reads 32-sector ECC blocks
    // RECOVERED ERROR: each batch is a plain zero-filled skip.
    let mut reader = fn_reader(sectors, |lba, _, _| {
        Err(Error::DiscRead {
            sector: lba.into(),
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::ScsiSense {
                sense_key: libfreemkv::scsi::SENSE_KEY_RECOVERED_ERROR,
                asc: 0x17,
                ascq: 0x01,
            }),
        })
    });
    let dir = tempfile::tempdir().unwrap();
    let iso_path = dir.path().join("d.iso");
    let ticks = Ticks::default();
    let opts = CopyOptions {
        progress: Some(&ticks),
        ..multipass_opts()
    };

    let result = copy(&blank_disc(sectors), &mut reader, &iso_path, &opts).expect("copy ok");
    assert_eq!(result.bytes_good, 0, "fixture: every read must fail");

    let ticks = ticks.0.into_inner().unwrap();
    assert!(!ticks.is_empty(), "at least one tick");
    for t in &ticks {
        assert_eq!(t.bytes_good_total, 0, "{t:?}");
        // Good, unreadable and pending partition the disc; retryable is a part of pending.
        assert_eq!(
            t.bytes_unreadable_total + t.bytes_pending_total,
            u64::from(sectors) * SECTOR_SIZE as u64,
            "some bytes are in no bucket: {t:?}"
        );
        assert!(t.bytes_retryable_total <= t.bytes_pending_total, "{t:?}");
    }
}
