//! Pass N over canonical damage profiles: the readable sectors of the damaged range are
//! recovered, every other one stays NonTrimmed for the next pass, and the number of reads is
//! bounded. Pass N is the handler chain of `recovery/section_recover.rs`, driven by
//! `recovery/patch.rs`.

#[path = "common/disc.rs"]
mod disc;
#[path = "common/fn_reader.rs"]
mod fn_reader;
#[path = "common/ticks.rs"]
mod ticks;

use disc::blank_disc;
use fn_reader::fn_reader;
use freemkv_engine::test_api::{CopyOptions, PatchOptions};
use freemkv_engine::{Mapfile, SectorStatus};
use libfreemkv::ScsiSense;
use libfreemkv::error::Error;
use libfreemkv::progress::PassKind;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use ticks::Ticks;

const SECTOR: u64 = 2048;

/// Never reads, however often it is tried.
const ALWAYS: usize = usize::MAX;

const MEDIUM: (u8, u8, u8) = (libfreemkv::scsi::SENSE_KEY_MEDIUM_ERROR, 0x11, 0x00);

/// A disc that is read except for one range.
struct Profile {
    sectors: u32,
    /// NonTrimmed: what the pass works on. The rest of the disc is Finished.
    range: Range<u32>,
    /// The sectors that fail. A read over one fails whole, as on a real drive.
    bad: Vec<u32>,
    /// Sense key, ASC and ASCQ of a failure.
    sense: (u8, u8, u8),
    /// How often a bad sector fails before it reads.
    fails: usize,
    /// How many readable sectors the pass may leave for the next one.
    missed: usize,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            sectors: 256,
            range: 100..116,
            bad: Vec::new(),
            sense: MEDIUM,
            fails: ALWAYS,
            missed: 0,
        }
    }
}

// The byte each sector is filled with.
fn lba_byte(lba: u32) -> u8 {
    lba as u8
}

// A zeroed image of `sectors` at `iso`, and its mapfile: `range` NonTrimmed, the rest Finished.
fn plant(iso: &Path, sectors: u32, range: &Range<u32>) {
    let total = u64::from(sectors) * SECTOR;
    std::fs::File::create(iso).unwrap().set_len(total).unwrap();
    let map_path = freemkv_engine::mapfile_path_for(iso);
    let mut map = Mapfile::create(&map_path, total, "test").unwrap();
    map.record(0, total, SectorStatus::Finished).unwrap();
    map.record(
        u64::from(range.start) * SECTOR,
        range.len() as u64 * SECTOR,
        SectorStatus::NonTrimmed,
    )
    .unwrap();
    map.flush().unwrap();
}

impl Profile {
    /// Runs Pass N and checks what it recovered. Returns the number of reads it made.
    #[track_caller]
    fn check(&self) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("disc.iso");
        plant(&iso, self.sectors, &self.range);

        let mut left: HashMap<u32, usize> = self.bad.iter().map(|&l| (l, self.fails)).collect();
        let (sense_key, asc, ascq) = self.sense;
        let mut reads = 0;
        let mut reader = fn_reader(self.sectors, |lba, count, buf| {
            reads += 1;
            for l in lba..lba + u32::from(count) {
                let Some(n) = left.get_mut(&l).filter(|n| **n > 0) else {
                    continue;
                };
                *n -= 1;
                return Err(Error::ScsiError {
                    opcode: libfreemkv::scsi::SCSI_READ_10,
                    status: libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION,
                    sense: Some(ScsiSense {
                        sense_key,
                        asc,
                        ascq,
                    }),
                });
            }
            for (l, sector) in (lba..).zip(buf.chunks_mut(SECTOR as usize)) {
                sector.fill(lba_byte(l));
            }
            Ok(())
        });
        // The map covers the disc and has a retryable range, so this copy is a patch pass.
        let opts = CopyOptions {
            multipass: true,
            ..Default::default()
        };
        let r = freemkv_engine::test_api::copy(&blank_disc(self.sectors), &mut reader, &iso, &opts)
            .expect("a failed read does not fail the pass");
        assert!(!r.halted);

        let dead: HashSet<u32> = match self.fails {
            ALWAYS => self.bad.iter().copied().collect(),
            _ => HashSet::new(),
        };
        let map = Mapfile::load(&freemkv_engine::mapfile_path_for(&iso)).unwrap();
        let stats = map.stats();
        assert_eq!(
            stats.bytes_unreadable, 0,
            "one pass never gives a sector up"
        );
        assert_eq!(
            stats.bytes_good + stats.bytes_pending,
            u64::from(self.sectors) * SECTOR
        );
        let finished = map.ranges_with(&[SectorStatus::Finished]);
        let image = std::fs::read(&iso).unwrap();
        let mut missed = 0;
        for lba in self.range.clone() {
            let pos = u64::from(lba) * SECTOR;
            let done = finished.iter().any(|&(p, n)| (p..p + n).contains(&pos));
            assert!(!(done && dead.contains(&lba)), "dead sector {lba} Finished");
            missed += usize::from(!done && !dead.contains(&lba));
            let sector = &image[pos as usize..][..SECTOR as usize];
            assert!(
                !done || sector.iter().all(|&b| b == lba_byte(lba)),
                "sector {lba} does not hold its own data"
            );
        }
        assert!(
            missed <= self.missed,
            "{missed} readable sectors not recovered"
        );
        assert_eq!(stats.bytes_pending, (dead.len() + missed) as u64 * SECTOR);
        reads
    }

    /// [`Self::check`], and no more than `max_reads` reads: a retry loop without an end takes
    /// hundreds.
    #[track_caller]
    fn check_within(&self, max_reads: usize) {
        let reads = self.check();
        assert!(reads <= max_reads, "{reads} reads, at most {max_reads}");
    }
}

#[test]
fn a_range_that_reads_is_recovered() {
    Profile::default().check_within(8);
}

#[test]
fn a_dead_range_stays_pending() {
    Profile {
        bad: (100..116).collect(),
        ..Default::default()
    }
    .check_within(200);
}

#[test]
fn good_sectors_between_bad_ones_are_recovered() {
    Profile {
        bad: (100..116).step_by(2).collect(),
        ..Default::default()
    }
    .check_within(220);
}

#[test]
fn a_good_middle_between_bad_edges_is_recovered() {
    Profile {
        bad: (100..104).chain(112..116).collect(),
        ..Default::default()
    }
    .check_within(120);
}

#[test]
fn one_bad_sector_costs_only_itself() {
    Profile {
        bad: vec![108],
        ..Default::default()
    }
    .check_within(80);
}

#[test]
fn a_bad_pit_costs_only_itself() {
    Profile {
        range: 100..124,
        bad: (108..116).collect(),
        ..Default::default()
    }
    .check_within(180);
}

// The handlers try a failed sector again within the same pass.
#[test]
fn sectors_that_read_on_the_third_attempt_are_recovered() {
    Profile {
        bad: (105..110).collect(),
        fails: 2,
        ..Default::default()
    }
    .check_within(100);
}

#[test]
fn a_sector_that_fails_only_in_a_batch_is_recovered() {
    Profile {
        bad: vec![108],
        fails: 1,
        ..Default::default()
    }
    .check_within(80);
}

// The range covers two ECC blocks, and the dead sector is in the lower one. HARDWARE ERROR and
// ILLEGAL REQUEST are also what a wedged drive answers.
#[test]
fn a_lasting_sense_of_any_kind_costs_only_its_sector() {
    for sense in [
        (0x03, 0x11, 0x05), // MEDIUM ERROR
        (0x04, 0x11, 0x00), // HARDWARE ERROR
        (0x05, 0x21, 0x00), // ILLEGAL REQUEST
        (0x0B, 0x00, 0x00), // ABORTED COMMAND
    ] {
        eprintln!("sense {sense:02x?}");
        Profile {
            range: 128..192,
            bad: vec![130],
            sense,
            ..Default::default()
        }
        .check();
    }
}

#[test]
fn a_not_ready_that_clears_costs_nothing() {
    Profile {
        range: 128..192,
        bad: vec![130],
        sense: (0x02, 0x04, 0x00),
        fails: 2,
        ..Default::default()
    }
    .check();
}

// A skip after a few failures must not leap over the 50 good sectors between two bad zones.
#[test]
fn a_wide_good_middle_is_not_skipped() {
    Profile {
        sectors: 1024,
        range: 100..200,
        bad: (100..125).chain(175..200).collect(),
        ..Default::default()
    }
    .check();
}

#[test]
fn several_good_middles_are_not_skipped() {
    Profile {
        sectors: 2048,
        range: 1000..1300,
        bad: (1000..1025).chain(1100..1125).chain(1200..1225).collect(),
        missed: 25, // of 225
        ..Default::default()
    }
    .check();
}

// `PatchOptions::block_sectors == Some(0)` is one sector: a read of none would never advance.
#[test]
fn patch_block_sectors_zero_does_not_busy_spin() {
    // A budget of reads, not of seconds: a healthy run needs 3, on any machine.
    const READ_BUDGET: usize = 512;
    let sectors = 256;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("disc.iso");
    plant(&iso, sectors, &(100..110));

    let halt = Arc::new(AtomicBool::new(false));
    let mut counts = Vec::new();
    let mut reader = fn_reader(sectors, |_, count, buf| {
        counts.push(count);
        if counts.len() >= READ_BUDGET {
            halt.store(true, Ordering::Relaxed);
        }
        buf.fill(0);
        Ok(())
    });
    let ticks = Ticks::default();
    let opts = PatchOptions {
        block_sectors: Some(0),
        wedged_threshold: 0,
        progress: Some(&ticks),
        halt: Some(halt.clone()),
        ..Default::default()
    };
    let out = freemkv_engine::test_api::patch(&blank_disc(sectors), &mut reader, &iso, &opts)
        .expect("patch returns Ok");

    assert!(!out.halted, "the pass used up its {READ_BUDGET} reads");
    assert!(counts.iter().all(|&count| count >= 1), "{counts:?}");
    assert_eq!(out.bytes_good, u64::from(sectors) * SECTOR);
    // The pass label the operator sees: a batch of one sector is a SCRAPE, a larger one a TRIM.
    let ticks = ticks.0.into_inner().unwrap();
    assert!(!ticks.is_empty());
    assert!(
        ticks
            .iter()
            .all(|t| matches!(t.kind, PassKind::Scrape { reverse: false })),
        "{ticks:?}"
    );
}
