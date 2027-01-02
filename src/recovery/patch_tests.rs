use super::*;
use crate::test_api::{patch, patch_with};
use crate::test_fixtures::{
    Before, PassTicks, Rip, assert_err, dead_bus, filled, fn_reader, labelled, medium_error, plant,
    pvd, sense_error,
};
use mapfile::SectorStatus::{Finished, NonTried, NonTrimmed, Unreadable};
use std::ops::Range;
use std::time::Duration;

fn guard_disc(sectors: u32) -> libfreemkv::Disc {
    libfreemkv::Disc {
        volume_id: "TESTDISC".into(),
        format: libfreemkv::DiscFormat::BluRay,
        ..crate::test_fixtures::blank_disc(sectors)
    }
}

/// A map of `sectors` read sectors but for the single ones `bad`.
fn damaged(sectors: u64, bad: &[u64]) -> Vec<(Range<u64>, SectorStatus)> {
    let bad = bad.iter().map(|&b| (b..b + 1, NonTrimmed));
    std::iter::once((0..sectors, Finished)).chain(bad).collect()
}

/// An `image` of a disc of `sectors`, read but for the single sectors `bad`.
fn ripped(sectors: u32, image: &[u8], bad: &[u64]) -> Rip {
    Rip::of(guard_disc(sectors)).left(image, &damaged(sectors.into(), bad))
}

fn blank_rip(sectors: u32, bad: &[u64]) -> Rip {
    ripped(sectors, &vec![0u8; sectors as usize * 2048], bad)
}

/// A pass over `rip` that leaves the bytes as they come from the disc.
fn raw_pass(rip: &Rip, reader: &mut dyn SectorSource) -> Result<PatchOutcome> {
    let opts = PatchOptions::for_patch_pass(false, None);
    patch(&rip.disc, reader, &rip.iso, &opts)
}

/// A disc of 4096 sectors that must not be read.
fn untouched() -> impl SectorSource {
    fn_reader(4096, |lba, _, _: &mut [u8]| panic!("read at {lba}"))
}

/// A reader of `fill` that always reads.
fn good(fill: u8) -> impl SectorSource {
    filled(0, fill, |_, _| None)
}

fn whole_disc_keys(fx: &crate::test_fixtures::Fx) -> libfreemkv::keys::KeyRing {
    use crate::test_fixtures::{Answer, Calls, K1, resolve};
    let scope = libfreemkv::keys::KeyScope::WholeDisc;
    resolve(fx, scope, &[(Answer::Keydb, &[K1])], &Calls::default()).unwrap()
}

// ── Before the first read ──

// Not even optional naming metadata is probed.
#[test]
fn patch_no_work_on_large_media_never_reads_source() {
    for (case, runs, scope, good, pending) in [
        ("finished", vec![(0..4096, Finished)], None, 4096, 0),
        // Damage outside the scope is not this pass's to report.
        (
            "scoped",
            vec![(0..4096, Finished), (1..2, Unreadable)],
            Some(vec![(0, 2048)]),
            4095,
            0,
        ),
        ("nontried", vec![(0..4096, NonTried)], None, 0, 4096),
    ] {
        let image = vec![0xA5; 4096 * 2048];
        let rip = Rip::of(guard_disc(4096)).left(&image, &runs).edit(|map| {
            if let Some(scope) = scope {
                map.set_scope(scope);
            }
        });
        let before = std::fs::read(rip.map_path()).unwrap();
        let opts = PatchOptions::for_patch_pass(true, None);
        let out = patch(&rip.disc, &mut untouched(), &rip.iso, &opts).unwrap();
        assert_eq!(
            (out.bytes_total, out.bytes_good, out.bytes_pending),
            (4096 * 2048, good * 2048, pending * 2048),
            "{case}"
        );
        let found = (out.bytes_recovered_this_pass, out.bytes_unreadable);
        assert_eq!(found, (0, 0), "{case}");
        assert!(!out.halted && !out.wedged_exit, "{case}");
        assert!(rip.image() == image, "{case}");
        assert_eq!(std::fs::read(rip.map_path()).unwrap(), before, "{case}");
    }
}

#[test]
fn patch_no_work_precancelled_stops_before_source_reads() {
    for (decrypt, with_keys) in [(true, true), (true, false), (false, true), (false, false)] {
        let case = format!("decrypt={decrypt}, keys={with_keys}");
        let image = vec![0xA5; 4096 * 2048];
        let rip = ripped(4096, &image, &[]);
        let before = std::fs::read(rip.map_path()).unwrap();
        let op = libfreemkv::Halt::new();
        op.cancel();
        let mut opts = PatchOptions::for_patch_pass(decrypt, None);
        opts.keys = with_keys.then(libfreemkv::keys::KeyRing::none);
        let result = patch_with(&op, &rip.disc, &mut untouched(), &rip.iso, &opts);
        let stopped = matches!(result, crate::EngineOutcome::Stopped(None));
        assert!(stopped, "{case}: {result:?}");
        assert!(rip.image() == image, "{case}");
        assert_eq!(std::fs::read(rip.map_path()).unwrap(), before, "{case}");
    }
}

// A pass walks only the bad ranges, so a Finished range past a cut, or a disc half of which the
// map leaves out, would pass for recovered data.
#[test]
fn patch_refuses_invalid_inputs_before_source_reads() {
    type Want = fn(&Error, u64) -> bool;
    let coverage: Want = |e, _| matches!(e, Error::MapfileInvalid { kind: "coverage" });
    // The image and the map, in halves of the disc.
    let gates: [(&str, u64, u64, Want); 5] = [
        (
            "an image cut short",
            1,
            2,
            |e, full| matches!(e, &Error::ImageTruncated { have, want } if (have, want) == (full / 2, full)),
        ),
        ("half a map of half an image", 1, 1, coverage),
        ("half a map of a whole image", 2, 1, coverage),
        ("identity", 2, 2, |e, _| {
            matches!(
                e,
                Error::MapfileInvalid {
                    kind: "disc-mismatch"
                }
            )
        }),
        ("no-key", 2, 2, |e, _| {
            e.code() == libfreemkv::error::E_NO_DISC_KEY
        }),
    ];
    for (gate, image, mapped, want) in gates {
        let mut disc = guard_disc(4096);
        let mut opts = PatchOptions::for_patch_pass(true, None);
        if gate == "identity" {
            let fx = crate::test_fixtures::bd_image(&[Some(crate::test_fixtures::K1)], 1);
            opts.keys = Some(whole_disc_keys(&fx));
            disc = fx.disc;
        }
        if gate == "no-key" {
            let aacs = libfreemkv::test_util::aacs_state();
            disc.aacs = Some(aacs.disc_hash(&"1".repeat(40)).build());
        }
        disc.encrypted = gate == "no-key";
        let (full, rip) = (disc.capacity_bytes, Rip::of(disc));
        std::fs::write(&rip.iso, vec![0; (full * image / 2) as usize]).unwrap();
        let total = full * mapped / 2;
        let mut map = Mapfile::create(&rip.map_path(), total, "vTEST").unwrap();
        map.record(0, total, Finished).unwrap();
        if gate == "identity" {
            map.set_disc_hash(&"2".repeat(40));
        }
        for damage in [false, true] {
            let case = format!("{gate}, damage={damage}");
            if damage {
                map.record(2048, 2048, NonTrimmed).unwrap();
            }
            map.flush().unwrap();
            let err = patch(&rip.disc, &mut untouched(), &rip.iso, &opts).unwrap_err();
            assert!(want(&err, full), "{case}: {err:?}");
            let op = libfreemkv::Halt::new();
            op.cancel();
            match patch_with(&op, &rip.disc, &mut untouched(), &rip.iso, &opts) {
                crate::EngineOutcome::Failed(e) => {
                    assert_eq!(e.code(), err.code(), "{case}: the gate wins over a Stop");
                }
                other => panic!("{case}: expected the same failure, got {other:?}"),
            }
        }
    }
}

// A character device always measures 0 bytes: the length gate would refuse every such pass.
#[test]
#[cfg(unix)]
fn patch_does_not_apply_the_truncation_gate_to_a_non_regular_destination() {
    let dev_null = std::path::Path::new("/dev/null");
    // The map of /dev/null is named after the disc: this one is the test's own.
    let mut disc = guard_disc(64);
    disc.volume_id = format!("fmkv-devnull-gate-{}", std::process::id());
    plant(&disc, dev_null, (0, 0), None, &[(0..64, Finished)]);
    assert_eq!(std::fs::metadata(dev_null).unwrap().len(), 0);
    let opts = PatchOptions::for_patch_pass(false, None);
    let r = patch(&disc, &mut untouched(), dev_null, &opts);
    let _ = std::fs::remove_file(disc.mapfile_for(dev_null));
    r.expect("a device has no length to compare");
}

#[test]
fn a_patch_keeps_the_excess_of_an_image_it_cannot_compare() {
    let rip = ripped(8, &[0u8; 12 * 2048], &[]);
    let opts = PatchOptions::for_patch_pass(true, None);
    patch(&rip.disc, &mut untouched(), &rip.iso, &opts).expect("nothing to read");
    assert_eq!(rip.image().len(), 12 * 2048);
}

#[test]
fn patch_refuses_an_image_of_the_other_mode() {
    for (case, encrypted, recorded, refused) in [
        ("a decrypted image", true, Some(false), true),
        ("no cipher, no difference", false, Some(false), false),
        ("no recorded mode", true, None, false),
    ] {
        let mut disc = guard_disc(8);
        disc.encrypted = encrypted;
        let rip = Rip::of(disc)
            .left(&[0x11u8; 8 * 2048], &damaged(8, &[3]))
            .edit(|map| {
                if let Some(raw) = recorded {
                    map.set_raw(raw);
                }
            });
        let r = raw_pass(&rip, &mut good(0x5A));
        if refused {
            assert_err!(r, Error::MapfileInvalid { kind: "mode" }, "{case}");
            let kept = rip.image() == [0x11u8; 8 * 2048];
            assert!(kept, "{case}: the image was written");
        } else {
            assert!(r.is_ok(), "{case}: {r:?}");
        }
    }
}

// A patch pass writes plaintext but keeps the disc's names: an ISO renames once, after its
// last pass (`plan::image`).
#[test]
fn patch_nonempty_decrypted_work_keeps_names_and_writes_plaintext() {
    let fx = crate::test_fixtures::bd_image(&[Some(crate::test_fixtures::K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "disc.iso");
    let full = fx.disc.capacity_bytes;
    let all = [(0..full / 2048, NonTrimmed)];
    plant(&fx.disc, &iso, (0, 0), None, &all);
    let mut opts = PatchOptions::for_patch_pass(true, None);
    opts.keys = Some(whole_disc_keys(&fx));
    let out = patch(&fx.disc, &mut fx.source(), &iso, &opts).unwrap();
    let recovered = (out.bytes_good, out.bytes_recovered_this_pass);
    assert_eq!(recovered, (full, full));

    let got = std::fs::read(&iso).unwrap();
    let (start, sectors) = fx.clip(0);
    let range = start as usize * 2048..(start + sectors) as usize * 2048;
    let mask = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        bytes.chunks_mut(192).for_each(|packet| packet[0] &= 0x3F);
        bytes
    };
    assert_eq!(mask(&got[range.clone()]), mask(&fx.img.plain[range]));
    let mut source = libfreemkv::test_util::MemSource::new(got);
    let fs = libfreemkv::read_filesystem(&mut source).unwrap();
    let key_file = fs.file_extents(&mut source, "/AACS/Unit_Key_RO.inf");
    assert!(key_file.is_ok());
    assert!(fs.find_dir("/SCAA").is_none());
}

// ── The scheduler ──

// The scoreboard keys on the name: two handlers of one name would share their ranking.
#[test]
fn flat_pool_is_all_tiers_with_unique_names() {
    let flat = build_flat_pool();
    let tiered: usize = (0..PATCH_TIERS).map(|t| build_tier_handlers(t).len()).sum();
    assert_eq!(flat.len(), tiered);
    let names: std::collections::BTreeSet<String> = flat.iter().map(|h| h.name()).collect();
    assert_eq!(names.len(), flat.len(), "{names:?}");
}

/// Clears this thread's scheduler knobs when the test ends, passed or not.
struct KnobGuard;
impl Drop for KnobGuard {
    fn drop(&mut self) {
        flat_mode_override(None);
        flat_budget_override(None);
    }
}

#[test]
fn flat_mode_toggle_reads_the_env_value() {
    for (value, flat) in [
        (None, false),
        (Some(""), false),
        (Some("0"), false),
        (Some("1"), true),
        (Some("true"), true),
    ] {
        assert_eq!(flat_mode_from_value(value), flat, "{value:?}");
    }
}

#[test]
fn patch_flat_mode_defaults_to_the_tier_ladder() {
    let _g = KnobGuard;
    for flat in [true, false] {
        flat_mode_override(Some(flat));
        assert_eq!(patch_flat_mode(), flat);
    }
    flat_mode_override(None);
    let env = std::env::var("FREEMKV_PATCH_FLAT").ok();
    assert_eq!(patch_flat_mode(), flat_mode_from_value(env.as_deref()));
}

// A budget of 0 would end every handler before its first read.
#[test]
fn flat_handler_budget_defaults_parses_and_floors() {
    for (value, secs) in [
        (None, 12),
        (Some("30"), 30),
        (Some("  7 "), 7),
        (Some("0"), 1),
        (Some(""), 12),
        (Some("abc"), 12),
        (Some("-5"), 12),
        (Some("12s"), 12),
    ] {
        assert_eq!(flat_budget_from_value(value), secs, "{value:?}");
    }
}

// A 19-digit typo once ended the pass in an `Instant + Duration` overflow.
#[test]
fn an_absurd_handler_budget_degrades_instead_of_panicking() {
    let now = Instant::now();
    for v in [u64::MAX.to_string(), "9999999999999999999".to_string()] {
        let deadline = handler_deadline(now, flat_budget_from_value(Some(&v)));
        assert!(deadline > now, "{v}");
    }
    let sane = handler_deadline(now, 12);
    assert_eq!(sane, now + Duration::from_secs(12), "not capped or rounded");
}

// Every read fails, so each handler yields on its own dead-read limit and the reads trace the
// scheduler's walk.
#[test]
fn the_flat_scheduler_finishes_a_range_before_starting_the_next() {
    // The larger range comes first in both schedulers.
    let (a, b) = (100..116u64, 1000..1004u64);
    let trace = |flat: bool| {
        flat_mode_override(Some(flat));
        let runs = [
            (0..2000, Finished),
            (a.clone(), NonTrimmed),
            (b.clone(), NonTrimmed),
        ];
        let rip = Rip::of(guard_disc(2000)).left(&vec![0u8; 2000 * 2048], &runs);
        let mut lbas = Vec::new();
        let mut reader = filled(0, 0, |lba, _| {
            lbas.push(u64::from(lba));
            Some(medium_error(lba))
        });
        raw_pass(&rip, &mut reader).expect("the pass completes");
        drop(reader);
        let last_a = lbas.iter().rposition(|l| a.contains(l));
        let first_b = lbas.iter().position(|l| b.contains(l));
        (
            last_a.expect("range A read"),
            first_b.expect("range B read"),
        )
    };
    let _g = KnobGuard;
    flat_budget_override(Some(1));
    let (last_a, first_b) = trace(true);
    assert!(last_a < first_b, "flat: A at {last_a}, B from {first_b}");
    let (last_a, first_b) = trace(false);
    assert!(last_a > first_b, "tiers: A at {last_a}, B from {first_b}");
}

// ── Reads that fail ──

#[test]
fn recovery_read_rejects_a_short_transfer() {
    struct ShortReader;
    impl SectorSource for ShortReader {
        fn read_sectors(&mut self, _: u32, _: u16, buf: &mut [u8], _: bool) -> Result<usize> {
            buf[..2048].fill(0x11);
            Ok(2048)
        }
    }
    let mut buf = vec![0xAAu8; 4 * 2048];
    let r = recovery_read(&mut ShortReader, 9, 4, &mut buf, true, false);
    // As `Drive::read_one` classifies a residual underrun.
    assert_err!(
        r,
        Error::DiscRead {
            sector: 9,
            status: None,
            sense: None
        }
    );
}

// The pass ends wedged, so the orchestrator spin-cycles the drive before the next one.
#[test]
fn a_drive_that_stops_answering_ends_the_pass_wedged() {
    type Fails = fn(u32) -> Error;
    let spread: Vec<u64> = (1..=10).map(|i| i * 100).collect();
    let drives: [(&str, &[u64], Fails, u32); 3] = [
        (
            "a crashed bridge",
            &[100, 200, 300],
            |lba| Error::DiscRead {
                sector: lba.into(),
                status: Some(libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE),
                sense: None,
            },
            1,
        ),
        // Tier 0 reads each sector 4 times: the 16th fast wedge sense is in the 4th range. Were
        // the streak not carried from range to range, nothing would trip before tier 2.
        (
            "a wedge in ranges of one sector",
            &spread,
            |lba| sense_error(lba, libfreemkv::scsi::SENSE_KEY_ILLEGAL_REQUEST, 0x21),
            16,
        ),
        ("no disc", &[100], |lba| sense_error(lba, 0x02, 0x3A), 4),
    ];
    for (case, bad, fails, want) in drives {
        let mut reads = 0;
        let mut reader = filled(0, 0, |lba, _| {
            reads += 1;
            Some(fails(lba))
        });
        let out = raw_pass(&blank_rip(2000, bad), &mut reader);
        drop(reader);
        let out = out.unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert!(out.wedged_exit && !out.halted, "{case}");
        assert_eq!(out.bytes_recovered_this_pass, 0, "{case}");
        assert_eq!(reads, want, "{case}");
    }
}

// ── The still-bad ranges ──

#[test]
fn subranges_from_section_and_basics() {
    let s = SubRanges::from_section(2048, 10 * 2048);
    assert!(!s.is_empty());
    assert_eq!(s.ranges(), &[(2048, 10 * 2048)]);
    assert!(SubRanges::from_section(2048, 0).is_empty());
    assert!(SubRanges::default().is_empty());
}

#[test]
fn subranges_remove_only_what_the_removals_cover() {
    type Spans<'a> = &'a [(u64, u64)];
    let cases: [(&str, (u64, u64), Spans<'_>, Spans<'_>); 7] = [
        ("middle", (0, 20), &[(8, 4)], &[(0, 8), (12, 8)]),
        ("prefix", (1000, 1000), &[(900, 200)], &[(1100, 900)]),
        ("suffix", (1000, 1000), &[(1800, 500)], &[(1000, 800)]),
        ("exact", (1000, 1000), &[(1000, 1000)], &[]),
        ("more than all", (1000, 1000), &[(0, 100_000)], &[]),
        (
            "after, before, and nothing",
            (1000, 1000),
            &[(5000, 1000), (0, 500), (1200, 0)],
            &[(1000, 1000)],
        ),
        (
            "across a gap",
            (0, 4096),
            &[(1024, 1024), (512, 2048)],
            &[(0, 512), (2560, 1536)],
        ),
    ];
    for (case, (pos, len), removals, want) in cases {
        let mut s = SubRanges::from_section(pos, len);
        removals.iter().for_each(|&(p, l)| s.remove(p, l));
        assert_eq!(s.ranges(), want, "{case}");
        let total: u64 = want.iter().map(|&(_, l)| l).sum();
        assert_eq!(s.total_len(), total, "{case}");
        assert_eq!(s.is_empty(), want.is_empty(), "{case}");
    }
}

// ── The consumer ──

fn sink_over(dir: &std::path::Path) -> (PatchSink, Arc<Mutex<SharedPatchState>>) {
    let iso = dir.join("out.iso");
    std::fs::write(&iso, vec![0u8; 8192]).unwrap();
    let map = Mapfile::create(&dir.join("out.map"), 8192, "test").unwrap();
    PatchSink::new(&iso, map, true, None).unwrap()
}

/// Sector `at`, recovered as `fill`.
fn recovered(at: u64, fill: u8) -> PatchItem {
    PatchItem::Recovered {
        pos: at * 2048,
        buf: vec![fill; 2048],
    }
}

fn good_bytes(shared: &Mutex<SharedPatchState>) -> u64 {
    lock_snapshot(shared).stats.bytes_good
}

// A typed failure from the writeback flusher (SyncTimeout, Halted) must reach the
// caller typed, not re-wrapped as IoError (read downstream as a dead USB bridge).
#[test]
fn a_typed_sync_failure_surfaces_typed_not_as_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, _) = sink_over(dir.path());
    let halt = libfreemkv::halt::Halt::new();
    halt.cancel();
    sink.out.file.set_halt(halt);
    let err = sink.close().err().expect("a halted fsync must fail");
    assert!(matches!(err, Error::Halted), "got {err:?}");
}

// The snapshot is replaced whole, so a panic elsewhere while holding its lock
// leaves nothing half-written: publishing and reporting keep going, no cascade.
#[test]
fn a_poisoned_snapshot_lock_does_not_cascade_the_panic() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, shared) = sink_over(dir.path());
    let poisoner = shared.clone();
    let _ = std::thread::spawn(move || {
        let _g = poisoner.lock().unwrap();
        panic!("poison the snapshot lock");
    })
    .join();
    assert!(shared.is_poisoned());

    sink.publish_now();
    let ticks = PassTicks::default();
    let opts = PatchOptions::for_patch_pass(true, Some(&ticks));
    let state = PatchLoopState::new(0, 1, 0);
    let halt = EngineHalt::legacy(None);
    let stop = report_patch_progress(None, &state, &opts, 8192, &shared, &halt);
    assert!(!stop);
    assert_eq!(
        ticks.all().len(),
        1,
        "the reporter still hears the snapshot"
    );
}

// Once the consumer's write failed, the producer stops on "consumer gone"; the
// pass must fail with the write's own error (ENOSPC/EIO), not that.
#[test]
fn a_failed_consumer_write_is_the_error_the_patch_reports() {
    let enospc = || {
        Err(Error::IoError {
            source: std::io::Error::other("ENOSPC"),
        })
    };
    let gone = Err(super::super::SendStall::ConsumerGone.into_error());
    let e = settle(gone, enospc(), true).err().unwrap();
    assert!(matches!(e, Error::IoError { .. }), "got {e:?}");
    // The consumer healthy: the producer's own failure stands.
    let own = Err(Error::DecryptFailed);
    let e = settle(own, enospc(), false).err().unwrap();
    assert!(matches!(e, Error::DecryptFailed), "got {e:?}");
}

// A sink abandoned by teardown writes nothing more: a later owner (the end-of-copy rename)
// may already have changed the image.
#[test]
fn a_disowned_patch_sink_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, _) = sink_over(dir.path());
    sink.out.map.disown_handle().disown();
    assert!(matches!(sink.apply(recovered(1, 1)).unwrap(), Flow::Stop));
    drop(sink);
    let image = std::fs::read(dir.path().join("out.iso")).unwrap();
    assert!(image.iter().all(|&b| b == 0));
}

// Sectors left out of a pass (an unsettled rename undo's) stay bad but are not its work: once
// the rest is recovered the bar is full.
#[test]
fn skipped_damage_does_not_hold_the_bar_short() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, shared) = sink_over(dir.path());
    sink.out.map.record(0, 8192, Finished).unwrap();
    sink.out.map.record(2048, 2048, NonTrimmed).unwrap();
    sink.publish_now();
    let ticks = PassTicks::default();
    let opts = PatchOptions::for_patch_pass(true, Some(&ticks));
    let state = PatchLoopState {
        skipped: 2048,
        ..PatchLoopState::new(0, 1, 3 * 2048)
    };
    let halt = EngineHalt::legacy(None);
    report_patch_progress(None, &state, &opts, 8192, &shared, &halt);
    let bar: Vec<_> = ticks
        .all()
        .iter()
        .map(|p| (p.work_done, p.work_total))
        .collect();
    assert_eq!(bar, [(3 * 2048, 3 * 2048)]);
}

#[test]
fn the_snapshot_follows_the_map_at_its_cadence_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, shared) = sink_over(dir.path());
    assert_eq!(good_bytes(&shared), 0);
    sink.out.map.record(0, 2048, Finished).unwrap();
    assert_eq!(good_bytes(&shared), 0, "recording alone does not publish");
    sink.republish(false);
    assert_eq!(good_bytes(&shared), 2048, "the first one publishes");
    sink.out.map.record(2048, 2048, Finished).unwrap();
    sink.republish(false);
    assert_eq!(good_bytes(&shared), 2048, "the next is inside the cadence");
    sink.republish(true);
    assert_eq!(good_bytes(&shared), 4096, "a forced one always publishes");
}

// A device that cannot sync (/dev/null) is never synced, even once the map is due.
#[cfg(unix)]
#[test]
fn a_non_regular_output_is_never_synced() {
    let dir = tempfile::tempdir().unwrap();
    let map = Mapfile::create(&dir.path().join("out.map"), 8192, "test").unwrap();
    let (mut sink, _) =
        PatchSink::new(std::path::Path::new("/dev/null"), map, false, None).unwrap();
    sink.out.persist_every = Duration::ZERO;
    assert!(sink.out.map.persist_due_after(sink.out.persist_every));
    assert!(sink.apply(recovered(0, 0)).is_ok());
}

// Over an in-memory image, whose `durable` copy is what a crash would keep.
fn mem_patch_sink(
    dir: &std::path::Path,
    sectors: u64,
) -> (
    PatchSink<crate::recovery::test_images::MemImage>,
    crate::recovery::test_images::MemImage,
) {
    let total = sectors * 2048;
    let img = crate::recovery::test_images::MemImage::filled(total as usize, 0);
    let map = Mapfile::create(&dir.join("out.map"), total, "test").unwrap();
    let (sink, _shared) = PatchSink::over(img.clone(), map, true, None);
    (sink, img)
}

// A NonTrimmed record can be the one that persists the map: it syncs the recovered bytes
// recorded before it, so a crash never finds them Finished but volatile.
#[test]
fn a_non_trimmed_record_that_persists_the_map_syncs_first() {
    let dir = tempfile::tempdir().unwrap();
    let map_path = dir.path().join("out.map");
    let (mut sink, img) = mem_patch_sink(dir.path(), 4);
    sink.apply(recovered(0, 0x5A)).unwrap();
    assert_eq!(img.state().syncs, 0, "not synced inside the interval");
    sink.out.persist_every = Duration::ZERO;
    let (pos, len) = (2048, 2048);
    sink.apply(PatchItem::NonTrimmed { pos, len }).unwrap();
    assert_eq!(img.state().syncs, 1);
    let mut expected = vec![0u8; 4 * 2048];
    expected[..2048].fill(0x5A);
    crate::recovery::test_images::assert_crash_safe(&map_path, &img, &expected);
    let on_disk = Mapfile::load(&map_path).unwrap();
    assert_eq!(on_disk.ranges_with(&[Finished]), [(0, 2048)]);
}

// A crash after any recovered span finds only durable spans Finished; close syncs the rest.
#[test]
fn a_patch_crash_after_any_item_finds_no_finished_range_without_its_data() {
    let dir = tempfile::tempdir().unwrap();
    let map_path = dir.path().join("out.map");
    let (mut sink, img) = mem_patch_sink(dir.path(), 8);
    let mut expected = vec![0u8; 8 * 2048];
    for i in 0..8u8 {
        if i == 3 {
            sink.out.persist_every = Duration::ZERO;
        }
        expected[usize::from(i) * 2048..][..2048].fill(i + 1);
        sink.apply(recovered(i.into(), i + 1)).unwrap();
        crate::recovery::test_images::assert_crash_safe(&map_path, &img, &expected);
    }
    sink.close().unwrap();
    assert!(img.state().durable == expected);
    let stats = Mapfile::load(&map_path).unwrap().stats();
    assert_eq!(stats.bytes_good, 8 * 2048);
}

// A publish rebuilds the drilldown only when the damage moved; the stats always follow.
#[test]
fn a_publish_rebuilds_the_damage_view_only_when_damage_changed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, _img) = mem_patch_sink(dir.path(), 4);
    let mut publish = |pos, status| {
        let map = &mut sink.out.map;
        map.record_unpersisted(pos, 2048, status).unwrap();
        sink.publish_now();
        Arc::clone(&sink.shared)
    };
    let shared = publish(2048, NonTrimmed);
    let damage = || lock_snapshot(&shared).damage_in_scope;
    assert_eq!(damage(), 2048, "new damage rebuilds the view");
    lock_snapshot(&shared).damage_in_scope = 7;
    publish(0, Finished);
    assert_eq!(damage(), 7, "unchanged damage keeps the view");
    assert_eq!(good_bytes(&shared), 2048, "the stats still follow");
    publish(2048, Finished);
    assert_eq!(damage(), 0, "recovered damage rebuilds it");
}

// A failed write (here part-way) or sync may be the latched failure of an earlier span: neither
// it nor the spans before it, whose bytes were never synced, may reach the map as Finished.
#[test]
fn a_failed_write_or_sync_leaves_no_unsynced_range_finished() {
    for write in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (mut sink, img) = mem_patch_sink(dir.path(), 4);
        sink.out.persist_every = Duration::MAX;
        sink.apply(recovered(0, 0x5A)).unwrap();
        assert_eq!(img.state().syncs, 0, "the first span is not durable yet");
        if write {
            img.state().fail_after = Some(100);
            assert!(sink.apply(recovered(1, 0x5A)).is_err());
            drop(sink);
        } else {
            img.state().fail_sync = true;
            assert!(sink.close().is_err());
        }
        let on_disk = Mapfile::load(&dir.path().join("out.map")).unwrap();
        let finished = on_disk.ranges_with(&[Finished]);
        assert!(finished.is_empty(), "write={write}: {finished:?}");
    }
}

// Once the image cannot be written the pass ends at the next read, not at the next recovery.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_write_ends_the_pass_at_the_next_read() {
    let rip = Rip::of(guard_disc(2000));
    std::os::unix::fs::symlink("/dev/full", &rip.iso).unwrap();
    let mut bad = vec![100];
    bad.extend((0..20).map(|i| 200 + i * 20));
    plant(&rip.disc, &rip.iso, (0, 0), None, &damaged(2000, &bad));
    let mut failed = 0;
    let mut reader = filled(0, 0x5A, |lba, _| {
        (lba != 100).then(|| {
            failed += 1;
            std::thread::sleep(Duration::from_millis(50));
            medium_error(lba)
        })
    });
    let r = raw_pass(&rip, &mut reader);
    drop(reader);
    assert_err!(r, Error::IoError { .. });
    assert!(failed < 20, "{failed} reads after the write failed");
}

// ── A Stop ──

/// A reader of 0x5A whose first read raises `op`.
fn stops_in_its_read(op: &libfreemkv::Halt) -> impl SectorSource {
    let op = op.clone();
    filled(0, 0x5A, move |_, _| {
        op.cancel();
        None
    })
}

#[test]
fn a_stop_during_the_last_read_is_a_stop_without_a_reporter() {
    let (rip, op) = (blank_rip(2000, &[100]), libfreemkv::Halt::new());
    let opts = PatchOptions::for_patch_pass(false, None);
    let mut reader = stops_in_its_read(&op);
    let out = patch_with(&op, &rip.disc, &mut reader, &rip.iso, &opts);
    assert!(out.value().expect("a stop is not an error").halted);
}

// A Stop that gives up on the output reports the undecryptable units of the map it last saved.
#[test]
fn a_stopped_patch_on_an_abandoned_output_reports_the_blanked_units_it_saved() {
    let (rip, op) = (blank_rip(2000, &[100]), libfreemkv::Halt::new());
    let halt = EngineHalt::new(&op, None);
    let opts = PatchOptions::for_patch_pass(false, None);
    let mut reader = stops_in_its_read(&op);
    crate::recovery::FIRST_BLANKED.set(40);
    crate::recovery::TEARDOWN_ERROR.set(Some(|| Error::Halted));
    let out = patch_titled(&rip.disc, &mut reader, &rip.iso, &opts, &halt, None, None);
    crate::recovery::FIRST_BLANKED.set(0);
    crate::recovery::TEARDOWN_ERROR.set(None);
    assert!(out.expect("a stop is not an error").halted);
    assert_eq!(halt.blanked(), 40);
}

// A Stop that drops the count of undecryptable units must drop their data too: kept without its
// count, the unit would read as good for ever.
#[test]
fn a_count_dropped_by_a_stop_takes_its_data_with_it() {
    use crate::recovery::{BufPool, send_bounded, stall_fixtures::Gate};
    use libfreemkv::io::pipeline::WRITE_THROUGH_DEPTH;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Gated {
        gate: Gate,
        taken: Arc<AtomicUsize>,
        recovered: Arc<AtomicUsize>,
    }
    impl Sink<PatchItem> for Gated {
        type Output = PatchSummary;
        fn apply(&mut self, item: PatchItem) -> std::result::Result<Flow, Error> {
            self.taken.fetch_add(1, Ordering::SeqCst);
            self.gate.wait();
            if matches!(item, PatchItem::Recovered { .. }) {
                self.recovered.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Flow::Continue)
        }
        fn close(self) -> std::result::Result<PatchSummary, Error> {
            Ok(PatchSummary {
                stats: MapStats::default(),
            })
        }
    }
    let wait_for = |n: &AtomicUsize, want: usize| {
        let t0 = Instant::now();
        while n.load(Ordering::SeqCst) < want {
            assert!(t0.elapsed() < Duration::from_secs(10), "the consumer hangs");
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let gate = Gate::shut();
    let (taken, recovered) = (Arc::<AtomicUsize>::default(), Arc::<AtomicUsize>::default());
    let consumer = Gated {
        gate: gate.clone(),
        taken: taken.clone(),
        recovered: recovered.clone(),
    };
    let pipe = Pipeline::spawn(WRITE_THROUGH_DEPTH, consumer).expect("spawn consumer");
    let halt = libfreemkv::halt::Halt::new();
    // One item in the consumer's hands, one filling the queue.
    for _ in 0..2 {
        assert!(send_bounded(&pipe, PatchItem::Publish, &halt).is_ok());
        wait_for(&taken, 1);
    }
    halt.cancel();
    let pool = BufPool::new(1, 0);
    let mut sink = PatchRecoverySink {
        pipe: &pipe,
        halt: &halt,
        pool: &pool,
        dropped: false,
    };
    assert!(sink.blanked(1).is_ok());
    gate.open();
    wait_for(&taken, 2);
    assert!(sink.recovered(0, &[0; 2048]).is_ok());
    pipe.finish().expect("the consumer ends");
    assert_eq!(recovered.load(Ordering::SeqCst), 0);
}

// ── What a pass reports ──

/// Every `work_done` of a pass over the single bad sectors `bad`.
fn reported_work(bad: &[u64], fail: impl FnMut(u32, u16) -> Option<Error> + Send) -> Vec<u64> {
    let (rip, ticks) = (blank_rip(2000, bad), PassTicks::default());
    let opts = PatchOptions::for_patch_pass(false, Some(&ticks));
    let mut reader = filled(0, 0x5A, fail);
    patch(&rip.disc, &mut reader, &rip.iso, &opts).expect("the pass completes");
    ticks.all().iter().map(|p| p.work_done).collect()
}

#[test]
fn a_patch_pass_ends_its_bar_on_the_final_state() {
    let done = reported_work(&[100, 200], |_, _| None);
    assert_eq!(done.last(), Some(&(2 * 2048)), "{done:?}");
}

#[test]
fn progress_follows_records_held_back_by_the_cadence() {
    let done = reported_work(&[100, 200, 300], |lba, count| {
        (lba..lba + u32::from(count)).contains(&300).then(|| {
            std::thread::sleep(Duration::from_millis(260));
            medium_error(lba)
        })
    });
    let seen = done.iter().filter(|&&d| d == 2 * 2048).count();
    assert!(seen >= 4, "{done:?}");
}

#[test]
fn a_pass_over_many_small_ranges_reports_at_its_cadence() {
    let bad: Vec<u64> = (0..20).map(|i| 100 + 20 * i).collect();
    let t0 = Instant::now();
    let reports = reported_work(&bad, |_, _| None).len() as u128;
    let elapsed = t0.elapsed();
    let allowed = 3 + elapsed.as_millis() / 250;
    assert!(reports <= allowed, "{reports} reports in {elapsed:?}");
}

#[test]
fn a_scoped_patch_lists_only_its_own_damage() {
    let mut rip = blank_rip(200, &[100, 150]);
    rip.disc.titles = vec![crate::test_fixtures::audio_title(&[(0, 200)], "eng")];
    let ticks = PassTicks::default();
    let opts = PatchOptions::for_patch_pass(false, Some(&ticks));
    let mut reader = filled(0, 0, |lba, _| Some(medium_error(lba)));
    let (halt, own) = (EngineHalt::legacy(None), [(100 * 2048, 2048)]);
    let (disc, iso) = (&rip.disc, &rip.iso);
    patch_titled(disc, &mut reader, iso, &opts, &halt, None, Some(&own)).unwrap();
    let listed: Vec<_> = ticks.all().iter().map(|p| p.located.num_ranges).collect();
    assert!(
        !listed.is_empty() && listed.iter().all(|&n| n == 1),
        "{listed:?}"
    );
}

// ── The disc in the drive ──

/// What a pass over an image of 200 sectors left.
struct After {
    result: Result<PatchOutcome>,
    image: Vec<u8>,
    /// As `(first, count)`.
    bad: Vec<(u64, u64)>,
}

fn pass_over(image: &[u8], bad: &[u64], reader: &mut dyn SectorSource) -> After {
    let rip = ripped(200, image, bad);
    After {
        result: raw_pass(&rip, reader),
        image: rip.image(),
        bad: rip.runs(&[NonTrimmed]),
    }
}

/// The image of the disc labelled `A`, its other descriptor sectors `rest`, with `excess`
/// sectors of something else past the disc's end.
fn image_of_a(rest: u8, excess: usize) -> Vec<u8> {
    let mut image = vec![0u8; 200 * 2048];
    image[16 * 2048..48 * 2048].fill(rest);
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    image.resize((200 + excess) * 2048, 0x77);
    image
}

fn all_reads() -> Before {
    Box::new(|_, _| None)
}

fn dead_from(first: u32, sectors: u32) -> Before {
    Box::new(move |lba, count| {
        let hit = lba < first + sectors && lba + u32::from(count) > first;
        hit.then(|| medium_error(lba))
    })
}

/// A unit attention of this ASC on the first read, and a bus lost for the reads numbered `lost`.
fn attention_then_lost(asc: u8, lost: Range<u32>) -> Before {
    let mut read = 0;
    Box::new(move |lba, _| {
        read += 1;
        match read {
            1 => Some(sense_error(lba, 0x06, asc)),
            _ => lost.contains(&read).then(dead_bus),
        }
    })
}

#[test]
fn a_patch_with_another_disc_in_the_drive_is_refused() {
    let short = image_of_a(0, 0);
    let long = image_of_a(0, 10);
    let cases: [(&str, &[u8], &[u64], Before); 5] = [
        ("seen at once", &short, &[100], all_reads()),
        // One dead sector does not hide the descriptor that names the disc.
        ("beside a dead descriptor", &short, &[100], dead_from(40, 1)),
        // A reset is told first, and says nothing of the disc.
        (
            "after a reset",
            &short,
            &[100],
            attention_then_lost(0x29, 0..0),
        ),
        ("a long image is not cut", &long, &[100], all_reads()),
        ("nor with nothing to do", &long, &[], all_reads()),
    ];
    for (case, image, bad, before) in cases {
        let after = pass_over(image, bad, &mut labelled(b'B', 200, before));
        assert_err!(
            after.result,
            Error::MapfileInvalid {
                kind: "disc-mismatch"
            },
            "{case}"
        );
        assert!(after.image == image, "{case}: the image was changed");
        let bad: Vec<_> = bad.iter().map(|&b| (b, 1)).collect();
        assert_eq!(after.bad, bad, "{case}");
    }
}

#[test]
fn a_patch_goes_on_unless_another_disc_is_proven() {
    let image = image_of_a(0, 0);
    // As the disc holds it.
    let read = image_of_a(0x5A, 0);
    let long = image_of_a(0, 10);
    type Case<'a> = (&'a str, u8, &'a [u8], &'a [u64], Before, usize);
    let cases: [Case<'_>; 7] = [
        ("same disc", b'A', &image, &[100], all_reads(), 200),
        (
            "same disc, the excess is cut",
            b'A',
            &long,
            &[],
            all_reads(),
            200,
        ),
        (
            "a long image not checked",
            b'A',
            &long,
            &[100],
            dead_from(16, 1),
            210,
        ),
        // With its first descriptor never read, the image holds nothing that names its disc.
        (
            "no descriptor held",
            b'B',
            &long,
            &[16, 100],
            all_reads(),
            210,
        ),
        (
            "no descriptor reads",
            b'B',
            &image,
            &[100],
            dead_from(16, 32),
            200,
        ),
        (
            "same disc after a reset",
            b'A',
            &read,
            &[100],
            attention_then_lost(0x28, 0..0),
            200,
        ),
        (
            "same disc after a reset and one lost reply",
            b'A',
            &read,
            &[100],
            attention_then_lost(0x28, 2..3),
            200,
        ),
    ];
    for (case, label, image, bad, before, sectors) in cases {
        let after = pass_over(image, bad, &mut labelled(label, 200, before));
        assert!(after.result.is_ok(), "{case}: {:?}", after.result);
        assert!(after.bad.is_empty(), "{case}: {:?}", after.bad);
        assert_eq!(after.image.len(), sectors * 2048, "{case}");
    }
}

// The first read reports a change (06/28), so the disc is another until shown to be the same.
#[test]
fn a_change_reported_before_the_pass_aborts_it_unless_the_disc_is_the_same() {
    let image = image_of_a(0, 0);
    for (case, lost, unreadable_image, bus) in [
        ("another disc", 0..0, 0, false),
        // One lost reply looks like a lost bus: asked again, the disc shows itself.
        ("another disc after one lost reply", 2..3, 0, false),
        ("an image that cannot be read", 0..0, 2, false),
        ("a bus lost while it is checked", 2..4, 0, true),
    ] {
        FAIL_WITNESS.set(unreadable_image);
        let before = attention_then_lost(0x28, lost);
        let after = pass_over(&image, &[100], &mut labelled(b'B', 200, before));
        FAIL_WITNESS.set(0);
        let e = after.result.expect_err(case);
        assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{case}: {e:?}");
        assert_eq!(e.is_scsi_transport_failure(), bus, "{case}: {e:?}");
        assert!(after.image == image, "{case}: the image was changed");
        assert_eq!(after.bad, [(100, 1)], "{case}");
    }
}

/// An image whose descriptors are 0x33 throughout: they name no volume, so the disc is checked
/// only once a read inside the pass reports a change.
fn unnamed_image() -> Vec<u8> {
    let mut image = vec![0u8; 200 * 2048];
    image[16 * 2048..48 * 2048].fill(0x33);
    image
}

/// The first `times` reads of the descriptors fail with this sense.
fn unsettled(mut times: u32, key: u8, asc: u8) -> Before {
    Box::new(move |lba, _| {
        let hit = lba == 16 && times > 0;
        times -= u32::from(hit);
        hit.then(|| sense_error(lba, key, asc))
    })
}

/// A pass over the unnamed image whose first read reports a change, with a disc of `witness`
/// descriptors and 0x5A elsewhere in the drive. Returns also the reads of sectors 100 and 150.
fn change_inside_the_pass(bad: &[u64], witness: u8, mut then: Before) -> (After, u32) {
    let (mut first, mut reads) = (true, 0);
    let mut reader = fn_reader(0, |lba, count, buf: &mut [u8]| {
        reads += u32::from(lba == 100 || lba == 150);
        if std::mem::take(&mut first) {
            return Err(sense_error(lba, 0x06, 0x28));
        }
        for (at, sector) in (lba..).zip(buf.chunks_mut(2048)) {
            let held = (16..48).contains(&at);
            sector.fill(if held { witness } else { 0x5A });
        }
        then(lba, count).map_or(Ok(()), Err)
    });
    (pass_over(&unnamed_image(), bad, &mut reader), reads)
}

// Nothing read from there on belongs to this image. 06/28 is reported only once, so a disc that
// cannot be checked is taken for another one.
#[test]
fn a_changed_disc_aborts_the_patch_pass() {
    let cases: [(&str, &[u64], Before, u32); 3] = [
        ("another disc", &[100, 150], all_reads(), 1),
        (
            "cannot be checked",
            &[100, 150],
            unsettled(u32::MAX, 0x03, 0x11),
            1,
        ),
        (
            "part of the descriptors held",
            &[20, 100, 150],
            all_reads(),
            0,
        ),
    ];
    for (case, bad, then, reads) in cases {
        let (after, read) = change_inside_the_pass(bad, 0x77, then);
        let e = after.result.expect_err(case);
        assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{case}: {e:?}");
        assert_eq!(read, reads, "{case}");
        let bad: Vec<_> = bad.iter().map(|&b| (b, 1)).collect();
        assert_eq!(after.bad, bad, "{case}");
    }
}

// A reset drive reports 06/28 too, and may not settle at once.
#[test]
fn a_unit_attention_with_the_same_disc_does_not_end_the_pass() {
    type Case<'a> = (&'a str, &'a [u64], Before, &'a [(u64, u64)]);
    let cases: [Case<'_>; 4] = [
        ("read at once", &[100, 150], all_reads(), &[]),
        (
            "two medium errors",
            &[100, 150],
            unsettled(2, 0x03, 0x11),
            &[],
        ),
        (
            "not ready for ten reads",
            &[100, 150],
            unsettled(10, 0x02, 0x04),
            &[],
        ),
        (
            "a dead descriptor",
            &[20, 100, 150],
            dead_from(20, 1),
            &[(20, 1)],
        ),
    ];
    for (case, bad, then, left) in cases {
        let (after, _) = change_inside_the_pass(bad, 0x33, then);
        assert!(after.result.is_ok(), "{case}: {:?}", after.result);
        assert_eq!(after.bad, left, "{case}");
    }
}

#[test]
fn a_stop_during_the_last_check_of_the_disc_is_a_stop() {
    let (rip, op) = (
        ripped(200, &unnamed_image(), &[100, 150]),
        libfreemkv::Halt::new(),
    );
    let (mut first, mut checks) = (true, 0);
    let mut reader = filled(0, 0x33, |lba, _| {
        if std::mem::take(&mut first) {
            return Some(sense_error(lba, 0x06, 0x28));
        }
        if lba != 16 {
            return None;
        }
        checks += 1;
        if checks == 3 {
            op.cancel();
        }
        Some(medium_error(lba))
    });
    let opts = PatchOptions::for_patch_pass(false, None);
    let out = patch_with(&op, &rip.disc, &mut reader, &rip.iso, &opts);
    assert!(out.value().expect("a Stop is not an error").halted);
    assert_eq!(rip.runs(&[NonTrimmed]), [(100, 1), (150, 1)]);
}

#[test]
fn only_volume_descriptors_name_a_disc() {
    assert!(names_volume(16, &pvd(b'A')));
    let mut udf = vec![0u8; 2048];
    udf[0] = 1;
    udf[12..16].copy_from_slice(&32u32.to_le_bytes());
    udf[4] = 1 + 32;
    assert!(names_volume(32, &udf));
    assert!(!names_volume(33, &udf), "another location");
    udf[4] = 0;
    assert!(!names_volume(32, &udf), "a wrong checksum");
    udf[0] = 9;
    udf[4] = 9 + 32;
    assert!(!names_volume(32, &udf), "an integrity descriptor");
    assert!(!names_volume(16, &[0u8; 2048]));
    for (kind, names, what) in [
        (255, false, "the set terminator"),
        (0, false, "a boot record"),
        (2, true, "a supplementary descriptor"),
    ] {
        let mut iso = pvd(b'A');
        iso[0] = kind;
        assert_eq!(names_volume(16, &iso), names, "{what}");
    }
}

// A directory opens and then fails its read, for any user.
#[cfg(unix)]
#[test]
fn an_image_whose_descriptors_cannot_be_read_says_so() {
    let rip = Rip::of(guard_disc(200));
    plant(&rip.disc, &rip.iso, (0, 0), None, &[(0..200, Finished)]);
    let (map, mut reader) = (rip.map(), labelled(b'B', 200, |_, _| None));
    std::fs::create_dir(&rip.iso).unwrap();
    let halt = EngineHalt::legacy(None);
    let text = crate::recovery::sweep_contract_tests::logged(|| {
        refuse_another_disc(&rip.iso, &map, &mut reader, &halt, false).expect("the pass goes on");
    });
    let said = text.contains("volume descriptors could not be read");
    assert!(said, "{text}");
}
