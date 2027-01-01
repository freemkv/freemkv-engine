use super::*;

/// A minimal disc for the image-length gate. Only capacity matters here.
fn guard_disc(sectors: u32) -> libfreemkv::Disc {
    libfreemkv::Disc {
        volume_id: "TESTDISC".into(),
        meta_title: None,
        format: libfreemkv::DiscFormat::BluRay,
        capacity_sectors: sectors,
        capacity_bytes: sectors as u64 * 2048,
        layers: 1,
        titles: vec![],
        region: libfreemkv::disc::DiscRegion::Free,
        aacs: None,
        css: None,
        encrypted: false,
        aacs_error: None,
        css_error: None,
        layer_map: None,
        content_format: libfreemkv::ContentFormat::BdTs,
    }
}

struct NoReader;
impl libfreemkv::sector::SectorSource for NoReader {
    fn read_sectors(
        &mut self,
        _lba: u32,
        _count: u16,
        _buf: &mut [u8],
        _decrypt: bool,
    ) -> std::result::Result<usize, libfreemkv::Error> {
        panic!("patch must not read this source");
    }
}

// A patch pass walks only BAD mapfile ranges, so a Finished range past a
// truncation point looks like recovered data. `patch` must refuse before
// reading a single sector, like `copy`/`sweep` already do (NoReader panics).
#[test]
fn patch_refuses_an_image_shorter_than_the_mapfile_describes() {
    let dir = std::env::temp_dir().join(format!("fmkv-patch-trunc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let iso = dir.join("short.iso");

    let sectors = 64u32;
    let disc = guard_disc(sectors);
    let full = disc.capacity_bytes;

    // The mapfile describes the WHOLE disc, with one bad range to patch.
    let mapfile_path = disc.mapfile_for(&iso);
    let _ = std::fs::remove_file(&mapfile_path);
    let mut mf = mapfile::Mapfile::create(&mapfile_path, full, "vTEST").unwrap();
    mf.record(0, full, mapfile::SectorStatus::Finished).unwrap();
    mf.record(2048, 2048, mapfile::SectorStatus::NonTrimmed)
        .unwrap();
    mf.flush().unwrap();

    // …but the image on disk is half that long.
    std::fs::write(&iso, vec![0u8; (full / 2) as usize]).unwrap();

    let opts = PatchOptions::for_patch_pass(true, None, None);
    let err = match patch(&disc, &mut NoReader, &iso, &opts) {
        Err(e) => e,
        Ok(_) => panic!("a truncated image must not be patched and called good"),
    };
    match err {
        Error::ImageTruncated { have, want } => {
            assert_eq!(have, full / 2, "reports the length actually found");
            assert_eq!(want, full, "reports the length the mapfile describes");
        }
        other => panic!("expected ImageTruncated, got {other:?}"),
    }

    let _ = std::fs::remove_file(&mapfile_path);
    let _ = std::fs::remove_dir_all(&dir);
}

// A mapfile covering only part of the disc must be REFUSED, not patched
// and reported complete: its last entry becomes the denominator for a
// disc whose other half was never read. `copy` refuses this; `patch` did not.
#[test]
fn patch_refuses_a_mapfile_that_does_not_cover_the_disc() {
    let dir = std::env::temp_dir().join(format!("fmkv-patch-cover-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let iso = dir.join("half.iso");

    let sectors = 64u32;
    let disc = guard_disc(sectors);
    // Literal, not derived from the disc: 64 sectors of 2048 = 131072.
    assert_eq!(disc.capacity_bytes, 131_072);
    let half = 65_536u64;

    let mapfile_path = disc.mapfile_for(&iso);
    let _ = std::fs::remove_file(&mapfile_path);
    let mut mf = mapfile::Mapfile::create(&mapfile_path, half, "vTEST").unwrap();
    mf.record(0, half, mapfile::SectorStatus::Finished).unwrap();
    mf.record(2048, 2048, mapfile::SectorStatus::NonTrimmed)
        .unwrap();
    mf.flush().unwrap();
    // The image matches the MAPFILE exactly, so the truncated-image gate
    // is satisfied — this must still be refused.
    std::fs::write(&iso, vec![0u8; half as usize]).unwrap();

    let opts = PatchOptions::for_patch_pass(true, None, None);
    let err = match patch(&disc, &mut NoReader, &iso, &opts) {
        Err(e) => e,
        Ok(out) => panic!(
            "a mapfile covering {} of {} bytes must not be patched (reported total {})",
            half, 131_072, out.bytes_total
        ),
    };
    match err {
        Error::MapfileInvalid { kind } => assert_eq!(kind, "coverage"),
        other => panic!("expected MapfileInvalid{{coverage}}, got {other:?}"),
    }

    let _ = std::fs::remove_file(&mapfile_path);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The gate must not fire on a healthy image — otherwise every normal
/// resume would be refused.
#[test]
fn patch_accepts_an_image_of_the_length_the_mapfile_describes() {
    let dir = std::env::temp_dir().join(format!("fmkv-patch-intact-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let iso = dir.join("full.iso");

    let sectors = 64u32;
    let disc = guard_disc(sectors);
    let full = disc.capacity_bytes;

    let mapfile_path = disc.mapfile_for(&iso);
    let _ = std::fs::remove_file(&mapfile_path);
    let mut mf = mapfile::Mapfile::create(&mapfile_path, full, "vTEST").unwrap();
    mf.record(0, full, mapfile::SectorStatus::Finished).unwrap();
    mf.flush().unwrap();
    std::fs::write(&iso, vec![0u8; full as usize]).unwrap();

    // Nothing bad to patch, so this returns without reading a sector; any
    // refusal at all (not just ImageTruncated) fails the healthy resume.
    let opts = PatchOptions::for_patch_pass(true, None, None);
    let out = match patch(&disc, &mut NoReader, &iso, &opts) {
        Ok(out) => out,
        Err(e) => panic!("an image of exactly the right length must be accepted: {e:?}"),
    };
    assert_eq!((out.bytes_total, out.bytes_good), (full, full));
    assert!(!out.halted && !out.wedged_exit);

    let _ = std::fs::remove_file(&mapfile_path);
    let _ = std::fs::remove_dir_all(&dir);
}

// Real-sized no-work passes must not probe even optional naming metadata. They
// still use the normal sink lifecycle and preserve map/image bytes and accounting.
#[test]
fn patch_no_work_on_large_media_never_reads_source() {
    use mapfile::SectorStatus::*;
    for mode in ["finished", "scoped", "nontried"] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("disc.iso");
        let disc = guard_disc(4096);
        let full = disc.capacity_bytes;
        let map_path = disc.mapfile_for(&iso);
        let mut map = mapfile::Mapfile::create(&map_path, full, "vTEST").unwrap();
        map.record(0, full, Finished).unwrap();
        let (good, pending, unreadable) = match mode {
            "scoped" => {
                map.record(2048, 2048, Unreadable).unwrap();
                map.set_scope(vec![(0, 2048)]);
                // Damage outside the scope is not this pass's to report.
                (full - 2048, 0, 0)
            }
            "nontried" => {
                map.record(0, full, NonTried).unwrap();
                (0, full, 0)
            }
            _ => (full, 0, 0),
        };
        map.flush().unwrap();
        let image = vec![0xA5; full as usize];
        std::fs::write(&iso, &image).unwrap();
        let before = std::fs::read(&map_path).unwrap();
        let mut source = NoWorkSource { reads: 0 };
        let out = patch(
            &disc,
            &mut source,
            &iso,
            &PatchOptions::for_patch_pass(true, None, None),
        )
        .unwrap();
        assert_eq!(source.reads, 0, "{mode}: no metadata or payload read");
        assert_eq!(
            (out.bytes_total, out.bytes_good, out.bytes_pending),
            (full, good, pending)
        );
        assert_eq!(
            (out.bytes_recovered_this_pass, out.bytes_unreadable),
            (0, unreadable)
        );
        assert!(!out.halted && !out.wedged_exit);
        assert_eq!(std::fs::read(&iso).unwrap(), image, "{mode}");
        assert_eq!(std::fs::read(&map_path).unwrap(), before, "{mode}");
    }
}

struct NoWorkSource {
    reads: usize,
}
impl libfreemkv::SectorSource for NoWorkSource {
    fn read_sectors(
        &mut self,
        lba: u32,
        _count: u16,
        _buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::Result<usize> {
        self.reads += 1;
        Err(libfreemkv::Error::DiscRead {
            sector: lba as u64,
            status: None,
            sense: None,
        })
    }
    fn capacity_sectors(&self) -> u32 {
        4096
    }
}

#[test]
fn patch_no_work_precancelled_stops_before_source_reads() {
    let mut missed = Vec::new();
    for (decrypt, with_keys) in [(true, true), (true, false), (false, true), (false, false)] {
        for entry in ["op", "extra", "legacy"] {
            let dir = tempfile::tempdir().unwrap();
            let iso = dir.path().join("disc.iso");
            let disc = guard_disc(4096);
            let full = disc.capacity_bytes;
            let map_path = disc.mapfile_for(&iso);
            let mut map = mapfile::Mapfile::create(&map_path, full, "vTEST").unwrap();
            map.record(0, full, mapfile::SectorStatus::Finished)
                .unwrap();
            map.flush().unwrap();
            let image = vec![0xA5; full as usize];
            std::fs::write(&iso, &image).unwrap();
            let before = std::fs::read(&map_path).unwrap();
            let op = libfreemkv::Halt::new();
            let mut opts = PatchOptions::for_patch_pass(decrypt, None, None);
            opts.keys = with_keys.then(libfreemkv::keys::KeyRing::none);
            if entry == "op" {
                op.cancel();
            } else {
                opts.halt = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                    true,
                )));
            }
            let mut source = NoWorkSource { reads: 0 };
            if entry == "legacy" {
                let result = patch(&disc, &mut source, &iso, &opts);
                if !matches!(result, Err(Error::Halted)) {
                    missed.push(format!(
                        "{entry}, decrypt={decrypt}, keys={with_keys}: {result:?}"
                    ));
                }
            } else {
                let result = super::patch_with(&op, &disc, &mut source, &iso, &opts);
                if !matches!(result, crate::EngineOutcome::Stopped(None)) {
                    missed.push(format!(
                        "{entry}, decrypt={decrypt}, keys={with_keys}: {result:?}"
                    ));
                }
            }
            assert_eq!(source.reads, 0, "{entry}");
            assert_eq!(std::fs::read(&iso).unwrap(), image, "{entry}");
            assert_eq!(std::fs::read(&map_path).unwrap(), before, "{entry}");
        }
    }
    assert!(
        missed.is_empty(),
        "pre-cancelled patch must stop: {missed:#?}"
    );
}

#[test]
fn patch_no_work_still_refuses_invalid_inputs_before_source_reads() {
    for gate in ["truncated", "coverage", "identity", "no-key"] {
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("disc.iso");
        let mut disc = guard_disc(4096);
        let mut opts = PatchOptions::for_patch_pass(true, None, None);
        if gate == "identity" {
            use crate::test_fixtures::{Answer, Calls, K1, bd_image, resolve};
            let fx = bd_image(&[Some(K1)], 1);
            opts.keys = Some(
                resolve(
                    &fx,
                    libfreemkv::keys::KeyScope::WholeDisc,
                    &[(Answer::Keydb, &[K1])],
                    &Calls::default(),
                )
                .unwrap(),
            );
            disc = fx.disc;
        }
        if gate == "no-key" {
            disc.aacs = Some(
                libfreemkv::test_util::aacs_state()
                    .disc_hash("1111111111111111111111111111111111111111")
                    .build(),
            );
        }
        disc.encrypted = gate == "no-key";
        let full = disc.capacity_bytes;
        let total = if gate == "coverage" { full / 2 } else { full };
        let mut map = mapfile::Mapfile::create(&disc.mapfile_for(&iso), total, "vTEST").unwrap();
        map.record(0, total, mapfile::SectorStatus::Finished)
            .unwrap();
        if gate == "identity" {
            map.set_disc_hash("2222222222222222222222222222222222222222");
        }
        map.flush().unwrap();
        std::fs::write(
            &iso,
            vec![0; if gate == "truncated" { full / 2 } else { full } as usize],
        )
        .unwrap();
        let mut source = NoWorkSource { reads: 0 };
        let err = patch(&disc, &mut source, &iso, &opts).unwrap_err();
        assert_eq!(source.reads, 0, "{gate}: {err:?}");
        let op = libfreemkv::Halt::new();
        op.cancel();
        match super::patch_with(&op, &disc, &mut source, &iso, &opts) {
            crate::EngineOutcome::Failed(cancelled_err) => assert_eq!(
                cancelled_err.code(),
                err.code(),
                "{gate}: existing gate wins over Stop"
            ),
            other => panic!("{gate}: expected the same validation failure, got {other:?}"),
        }
        assert_eq!(source.reads, 0, "{gate}: cancelled validation");
        match gate {
            "truncated" => assert!(matches!(err, Error::ImageTruncated { .. }), "{err:?}"),
            "coverage" => assert!(
                matches!(err, Error::MapfileInvalid { kind: "coverage" }),
                "{err:?}"
            ),
            "identity" => assert!(
                matches!(
                    err,
                    Error::MapfileInvalid {
                        kind: "disc-mismatch"
                    }
                ),
                "{err:?}"
            ),
            _ => assert_eq!(err.code(), libfreemkv::error::E_NO_DISC_KEY, "{err:?}"),
        }
    }
}

// A patch pass writes plaintext but keeps the disc's names: an ISO renames once, after its
// last pass (`plan::image`).
#[test]
fn patch_nonempty_decrypted_work_keeps_names_and_writes_plaintext() {
    use crate::test_fixtures::{Answer, Calls, K1, bd_image, resolve};
    let fx = bd_image(&[Some(K1)], 1);
    let keys = resolve(
        &fx,
        libfreemkv::keys::KeyScope::WholeDisc,
        &[(Answer::Keydb, &[K1])],
        &Calls::default(),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let iso = fx.write(dir.path(), "disc.iso");
    let full = fx.disc.capacity_bytes;
    let mut map = mapfile::Mapfile::create(&fx.disc.mapfile_for(&iso), full, "vTEST").unwrap();
    map.record(0, full, mapfile::SectorStatus::NonTrimmed)
        .unwrap();
    map.flush().unwrap();
    let mut opts = PatchOptions::for_patch_pass(true, None, None);
    opts.keys = Some(keys);
    let out = patch(&fx.disc, &mut fx.source(), &iso, &opts).unwrap();
    assert_eq!(
        (out.bytes_good, out.bytes_recovered_this_pass),
        (full, full)
    );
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
    assert!(
        fs.file_extents(&mut source, "/AACS/Unit_Key_RO.inf")
            .is_ok()
    );
    assert!(fs.find_dir("/SCAA").is_none());
}

// A NON-REGULAR destination is exempt from the truncation gate: a
// character device like `/dev/null` always stat's as 0 bytes regardless
// of writes, so an unconditional length gate would refuse every such pass.
#[test]
#[cfg(unix)]
fn patch_does_not_apply_the_truncation_gate_to_a_non_regular_destination() {
    let dev_null = std::path::Path::new("/dev/null");

    // Unique volume id → a unique temp mapfile name (`mapfile_for` derives
    // the /dev/null mapfile name from the disc), so this cannot collide
    // with a concurrently-running test's mapfile.
    let mut disc = guard_disc(64);
    disc.volume_id = format!("fmkv-devnull-gate-{}", std::process::id());
    let full = disc.capacity_bytes;

    let mapfile_path = disc.mapfile_for(dev_null);
    let _ = std::fs::remove_file(&mapfile_path);
    let mut mf = mapfile::Mapfile::create(&mapfile_path, full, "vTEST").unwrap();
    mf.record(0, full, mapfile::SectorStatus::Finished).unwrap();
    mf.flush().unwrap();

    // /dev/null reports len 0 while the mapfile describes `full` bytes:
    // the short-image condition is satisfied, and must NOT fire. Nothing is
    // bad, so the pass reads no sector (NoReader would panic).
    assert_eq!(
        std::fs::metadata(dev_null).unwrap().len(),
        0,
        "precondition: the character device measures as zero-length"
    );
    let opts = PatchOptions::for_patch_pass(false, None, None);
    let r = patch(&disc, &mut NoReader, dev_null, &opts);
    let _ = std::fs::remove_file(&mapfile_path);
    match r {
        Err(Error::ImageTruncated { have, want }) => panic!(
            "a /dev/null patch pass must not be refused as truncated \
                 (have={have}, want={want}) — a character device has no meaningful length"
        ),
        Err(other) => panic!("unexpected patch failure: {other:?}"),
        Ok(_) => {}
    }
}

/// The flat bandit pool must contain every handler from every tier, with a
/// UNIQUE name per config — the scoreboard keys on the name, so any two
/// handlers sharing a name would blur each other's decayed-yield ranking.
#[test]
fn flat_pool_is_all_tiers_with_unique_names() {
    let flat = build_flat_pool();
    let tiered: usize = (0..PATCH_TIERS).map(|t| build_tier_handlers(t).len()).sum();
    assert_eq!(
        flat.len(),
        tiered,
        "flat pool must equal the sum of all tier rosters"
    );
    let mut names: Vec<String> = flat.iter().map(|h| h.name()).collect();
    let total = names.len();
    names.sort();
    names.dedup();
    assert_eq!(
        names.len(),
        total,
        "every flat-pool handler must have a unique scoreboard name"
    );
}

// Scheduler knobs (`FREEMKV_PATCH_FLAT`, `FREEMKV_PATCH_FLAT_BUDGET`). Tests
// used to WRITE real env vars under a mutex, unsound since sibling tests touch
// the environment concurrently regardless; now parsing uses pure fns / a thread-local.

/// Restores both thread-local knob overrides on drop, including on panic,
/// so a failing assertion cannot leak a knob into the next test that runs
/// on this thread.
struct KnobGuard;
impl Drop for KnobGuard {
    fn drop(&mut self) {
        flat_mode_override(None);
        flat_budget_override(None);
    }
}

// The flat-mode toggle's parsing rule: unset / empty / "0" → tier ladder,
// anything else → flat bandit. Calls the real function, not a
// locally-defined copy that could drift from it silently.
#[test]
fn flat_mode_toggle_reads_the_env_value() {
    assert!(
        !flat_mode_from_value(None),
        "unset must keep the proven tier ladder"
    );
    assert!(!flat_mode_from_value(Some("")), "empty is not an opt-in");
    assert!(
        !flat_mode_from_value(Some("0")),
        "0 is the explicit off switch"
    );

    assert!(flat_mode_from_value(Some("1")), "1 selects the flat bandit");
    assert!(
        flat_mode_from_value(Some("true")),
        "any non-empty, non-zero value opts in — not just \"1\""
    );
}

// `patch_flat_mode` — the function production calls — really is that
// rule plus the env lookup, not a second copy of it.
#[test]
fn patch_flat_mode_defaults_to_the_tier_ladder() {
    let _g = KnobGuard;
    flat_mode_override(Some(true));
    assert!(
        patch_flat_mode(),
        "the override reaches the production reader"
    );
    flat_mode_override(Some(false));
    assert!(!patch_flat_mode());
    flat_mode_override(None);
    assert_eq!(
        patch_flat_mode(),
        flat_mode_from_value(std::env::var("FREEMKV_PATCH_FLAT").ok().as_deref()),
        "with no override, the reader is exactly the parsed env value"
    );
}

// The flat per-handler EXPLORE budget, exercised through the real
// function: a wrong default or missing floor either starves the pool or
// spins forever on a handler with a zero-second deadline.
#[test]
fn flat_handler_budget_defaults_parses_and_floors() {
    assert_eq!(flat_budget_from_value(None), 12, "shipped default is 12 s");
    assert_eq!(
        flat_budget_from_value(Some("30")),
        30,
        "an override is honoured"
    );
    assert_eq!(
        flat_budget_from_value(Some("  7 ")),
        7,
        "surrounding space is trimmed"
    );

    // A zero/negative budget would make every deadline already-expired, so
    // handlers would be entered and abandoned without a single read.
    assert_eq!(flat_budget_from_value(Some("0")), 1, "floored at 1 s");

    // Garbage must fall back to the default, not to 0 and not to a panic.
    for junk in ["", "abc", "-5", "12s"] {
        assert_eq!(
            flat_budget_from_value(Some(junk)),
            12,
            "unparseable {junk:?} must fall back to the default"
        );
    }
}

// A misconfigured budget must not take the pass down with it: a 19-digit
// typo in an env var previously aborted the pass via `Instant + Duration`
// overflow. Asserts the requirement, not the fix's specific ceiling.
#[test]
fn an_absurd_handler_budget_degrades_instead_of_panicking() {
    let now = std::time::Instant::now();
    for v in [u64::MAX.to_string(), "9999999999999999999".to_string()] {
        let secs = flat_budget_from_value(Some(&v));
        let deadline = handler_deadline(now, secs);
        assert!(
            deadline > now,
            "a deadline in the past is not a degradation, it is a different bug"
        );
    }
    // The ordinary case is untouched: a sane budget is exactly `now + secs`.
    assert_eq!(
        handler_deadline(now, 12),
        now + std::time::Duration::from_secs(12),
        "a workable budget must not be capped, clamped or rounded"
    );
}

/// A reader that fails every read and remembers the LBA order it was asked
/// for. Every handler therefore yields on its own dead-read limit, and the
/// recorded sequence is a direct trace of the SCHEDULER's walk.
struct TraceReader {
    lbas: Vec<u32>,
}
impl libfreemkv::sector::SectorSource for TraceReader {
    fn read_sectors(
        &mut self,
        lba: u32,
        _count: u16,
        _buf: &mut [u8],
        _decrypt: bool,
    ) -> std::result::Result<usize, libfreemkv::Error> {
        self.lbas.push(lba);
        // An ORDINARY bad sector (CHECK CONDITION / medium error): must not
        // be mistaken for a transport fault, which would end the pass early
        // and destroy the trace.
        Err(Error::DiscRead {
            sector: lba as u64,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: 0x03,
                asc: 0x11,
                ascq: 0x00,
            }),
        })
    }
}

/// Run one real patch pass over two bad ranges and return the LBA trace.
/// The caller owns the flat-mode knob (via `flat_mode_override`) around this.
fn trace_two_range_pass(tag: &str, a: (u32, u32), b: (u32, u32)) -> Vec<u32> {
    let dir = std::env::temp_dir().join(format!("fmkv-flat-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let iso = dir.join("trace.iso");

    let disc = guard_disc(2000);
    let full = disc.capacity_bytes;
    let mapfile_path = disc.mapfile_for(&iso);
    let _ = std::fs::remove_file(&mapfile_path);
    let mut mf = mapfile::Mapfile::create(&mapfile_path, full, "vTEST").unwrap();
    mf.record(0, full, mapfile::SectorStatus::Finished).unwrap();
    for &(lba, count) in &[a, b] {
        mf.record(
            lba as u64 * 2048,
            count as u64 * 2048,
            mapfile::SectorStatus::NonTrimmed,
        )
        .unwrap();
    }
    mf.flush().unwrap();
    std::fs::write(&iso, vec![0u8; full as usize]).unwrap();

    let mut reader = TraceReader { lbas: Vec::new() };
    let opts = PatchOptions::for_patch_pass(false, None, None);
    patch(&disc, &mut reader, &iso, &opts).expect("the pass itself must complete");

    let _ = std::fs::remove_dir_all(&dir);
    reader.lbas
}

// END-TO-END through the FLAT scheduler: with `FREEMKV_PATCH_FLAT` set,
// `PatchCtx::run` finishes each range's whole handler pool before moving on;
// the tier ladder instead sweeps every range at tier 0, then again at tier 1.
#[test]
fn the_flat_scheduler_finishes_a_range_before_starting_the_next() {
    // Range A is the LARGER one, so the (size desc, pos asc) sort puts it
    // first in BOTH schedulers — the only variable left is the walk shape.
    let a = (100u32, 16u32);
    let b = (1000u32, 4u32);
    let in_a = |l: &u32| *l >= a.0 && *l < a.0 + a.1;
    let in_b = |l: &u32| *l >= b.0 && *l < b.0 + b.1;

    let _g = KnobGuard;
    // A 1 s per-handler budget keeps the pass quick; the handlers all yield
    // on dead reads long before it, so it does not change the walk.
    flat_budget_override(Some(1));

    flat_mode_override(Some(true));
    let flat = trace_two_range_pass("flat", a, b);
    flat_mode_override(Some(false));
    let tiered = trace_two_range_pass("tier", a, b);
    drop(_g);

    // Both schedulers must actually visit both ranges, or the ordering
    // assertions below would hold vacuously.
    for (name, trace) in [("flat", &flat), ("tiered", &tiered)] {
        assert!(
            trace.iter().any(in_a) && trace.iter().any(in_b),
            "{name}: both bad ranges must be attempted (trace: {trace:?})"
        );
    }

    let last_a = flat.iter().rposition(in_a).unwrap();
    let first_b = flat.iter().position(in_b).unwrap();
    assert!(
        last_a < first_b,
        "FLAT: the whole handler pool must finish range A before range B is \
             touched — range A was read again at trace index {last_a}, after \
             range B started at {first_b} (trace: {flat:?})"
    );

    // The contrast that proves the trace really observes the scheduler:
    // the default ladder DOES come back to range A after range B.
    let last_a_t = tiered.iter().rposition(in_a).unwrap();
    let first_b_t = tiered.iter().position(in_b).unwrap();
    assert!(
        last_a_t > first_b_t,
        "TIERED: the breadth-first ladder must revisit range A on a later \
             tier, after range B's tier-0 pass (trace: {tiered:?})"
    );
}

// A reader that under-delivers must not have its buffer believed.
#[test]
fn recovery_read_rejects_a_short_transfer() {
    /// Reports `Ok(full)` while filling only the FIRST sector.
    struct ShortReader;
    impl SectorSource for ShortReader {
        fn read_sectors(
            &mut self,
            _lba: u32,
            _count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> Result<usize> {
            buf[..2048].fill(0x11);
            Ok(2048)
        }
    }

    // 4 sectors requested, 1 delivered.
    let mut buf = vec![0xAAu8; 4 * 2048];
    let err = recovery_read(&mut ShortReader, 9, 4, &mut buf, true, false)
        .expect_err("a short transfer is a failed read, not a partial success");
    assert!(
        matches!(
            err,
            Error::DiscRead {
                sector: 9,
                status: None,
                sense: None
            }
        ),
        "classified exactly as Drive::read_one classifies a residual \
             underrun, got {err:?}"
    );
}

// SubRanges — the still-bad work-list the per-section recovery phases (#50)
// shrink. Pure data structure; exhaustively tested so each future phase
// helper can assert on its residual ranges.

#[test]
fn subranges_from_section_and_basics() {
    let s = SubRanges::from_section(2048, 10 * 2048);
    assert!(!s.is_empty());
    assert_eq!(s.total_len(), 10 * 2048);
    assert_eq!(s.ranges(), &[(2048, 10 * 2048)]);
    assert!(SubRanges::from_section(2048, 0).is_empty());
    assert!(SubRanges::default().is_empty());
}

#[test]
fn subranges_remove_middle_splits() {
    // [0,20k) minus [8k,12k) -> [0,8k) + [12k,20k)
    let mut s = SubRanges::from_section(0, 20 * 1024);
    s.remove(8 * 1024, 4 * 1024);
    assert_eq!(s.ranges(), &[(0, 8 * 1024), (12 * 1024, 8 * 1024)]);
    assert_eq!(s.total_len(), 16 * 1024);
}

#[test]
fn subranges_remove_prefix_suffix_and_whole() {
    // prefix
    let mut s = SubRanges::from_section(1000, 1000);
    s.remove(900, 200); // [1000,1100) trimmed off the front
    assert_eq!(s.ranges(), &[(1100, 900)]);
    // suffix
    let mut s = SubRanges::from_section(1000, 1000);
    s.remove(1800, 500); // [1800,2000) trimmed off the back
    assert_eq!(s.ranges(), &[(1000, 800)]);
    // whole (exact + over-cover both clear it)
    let mut s = SubRanges::from_section(1000, 1000);
    s.remove(1000, 1000);
    assert!(s.is_empty());
    let mut s = SubRanges::from_section(1000, 1000);
    s.remove(0, 100_000);
    assert!(s.is_empty());
}

#[test]
fn subranges_remove_gap_and_zero_are_noops() {
    let mut s = SubRanges::from_section(1000, 1000);
    s.remove(5000, 1000); // disjoint, after
    s.remove(0, 500); // disjoint, before
    s.remove(1200, 0); // zero-len
    assert_eq!(s.ranges(), &[(1000, 1000)]);
}

#[test]
fn subranges_remove_spanning_two_ranges() {
    // two sub-ranges, removal straddling the gap trims the inner edges
    let mut s = SubRanges::from_section(0, 4096);
    s.remove(1024, 1024); // -> [0,1024) + [2048,4096)
    assert_eq!(s.ranges(), &[(0, 1024), (2048, 2048)]);
    s.remove(512, 2048); // covers tail of first + head of second
    assert_eq!(s.ranges(), &[(0, 512), (2560, 1536)]);
}

// A typed failure from the writeback flusher (SyncTimeout, Halted) must reach the
// caller typed, not re-wrapped as IoError (read downstream as a dead USB bridge).
#[test]
fn a_typed_sync_failure_surfaces_typed_not_as_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("out.iso");
    std::fs::write(&iso, vec![0u8; 8192]).unwrap();
    let map = Mapfile::create(&dir.path().join("out.map"), 8192, "test").unwrap();
    let (mut sink, _shared) = PatchSink::new(&iso, map, true, None).unwrap();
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
    let iso = dir.path().join("out.iso");
    std::fs::write(&iso, vec![0u8; 8192]).unwrap();
    let map = Mapfile::create(&dir.path().join("out.map"), 8192, "test").unwrap();
    let (mut sink, shared) = PatchSink::new(&iso, map, true, None).unwrap();
    let poisoner = shared.clone();
    let _ = std::thread::spawn(move || {
        let _g = poisoner.lock().unwrap();
        panic!("poison the snapshot lock");
    })
    .join();
    assert!(shared.is_poisoned());

    sink.publish_now();
    let calls = std::sync::atomic::AtomicU32::new(0);
    let reporter = |e: &libfreemkv::Event<'_>| {
        if let libfreemkv::Event::Pass(_) = e {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    };
    let opts = PatchOptions::for_patch_pass(true, Some(&reporter), None);
    let state = PatchLoopState::new(0, 1, 0);
    let disc = guard_disc(4);
    assert!(!report_patch_progress(
        disc.titles.first(),
        &state,
        &opts,
        8192,
        &shared,
        &EngineHalt::legacy(None),
    ));
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the reporter still hears the snapshot"
    );
}

/// Fails every read with one fixed error, counting the reads.
struct FixedErrReader {
    err: fn(u32) -> Error,
    reads: u32,
}
impl libfreemkv::sector::SectorSource for FixedErrReader {
    fn read_sectors(
        &mut self,
        lba: u32,
        _count: u16,
        _buf: &mut [u8],
        _decrypt: bool,
    ) -> std::result::Result<usize, libfreemkv::Error> {
        self.reads += 1;
        Err((self.err)(lba))
    }
}

/// One real patch pass over single-sector bad ranges at `lbas` (a 2000-sector disc).
fn patch_bad_sectors(tag: &str, lbas: &[u32], reader: &mut FixedErrReader) -> PatchOutcome {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join(format!("{tag}.iso"));
    let disc = guard_disc(2000);
    let full = disc.capacity_bytes;
    let mapfile_path = disc.mapfile_for(&iso);
    let mut mf = mapfile::Mapfile::create(&mapfile_path, full, "vTEST").unwrap();
    mf.record(0, full, mapfile::SectorStatus::Finished).unwrap();
    for &lba in lbas {
        mf.record(lba as u64 * 2048, 2048, mapfile::SectorStatus::NonTrimmed)
            .unwrap();
    }
    mf.flush().unwrap();
    std::fs::write(&iso, vec![0u8; full as usize]).unwrap();
    let opts = PatchOptions::for_patch_pass(false, None, None);
    patch(&disc, reader, &iso, &opts).expect("a dead bus ends the pass, it does not fail it")
}

// A bridge crash (status 0xFF) on the first read ends the whole pass wedged, with
// no further reads: the orchestrator spin-cycles the drive before the next pass.
#[test]
fn a_transport_failure_ends_the_patch_pass_after_one_read() {
    let mut reader = FixedErrReader {
        err: |lba| Error::DiscRead {
            sector: lba as u64,
            status: Some(libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE),
            sense: None,
        },
        reads: 0,
    };
    let out = patch_bad_sectors("transport", &[100, 200, 300], &mut reader);
    assert!(out.wedged_exit, "a dead bus must end the pass wedged");
    assert!(!out.halted);
    assert_eq!(reader.reads, 1, "no read after the transport failure");
    assert_eq!(out.bytes_recovered_this_pass, 0);
}

// The wedge streak is carried across ranges: 1-sector ranges each see only a
// few fast wedge senses, yet the pass aborts once 16 accumulate in total.
#[test]
fn the_wedge_streak_carries_across_ranges_to_abort_the_pass() {
    let mut reader = FixedErrReader {
        err: |lba| Error::DiscRead {
            sector: lba as u64,
            status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
            sense: Some(libfreemkv::scsi::ScsiSense {
                sense_key: libfreemkv::scsi::SENSE_KEY_ILLEGAL_REQUEST,
                asc: 0x21,
                ascq: 0x00,
            }),
        },
        reads: 0,
    };
    let lbas: Vec<u32> = (1..=10).map(|i| i * 100).collect();
    let out = patch_bad_sectors("wedge", &lbas, &mut reader);
    assert!(out.wedged_exit, "a wedged drive must end the pass");
    // Tier 0 reads each 1-sector range 4 times (one per scout): the 16th wedge
    // sense lands in the 4th range. Without the carry nothing trips until tier 2.
    assert_eq!(reader.reads, 16);
}

// R7: once the consumer's write failed, the producer stops on "consumer gone"; the
// pass must fail with the write's own error (ENOSPC/EIO), not that.
#[test]
fn a_failed_consumer_write_is_the_error_the_patch_reports() {
    let enospc = || Error::IoError {
        source: std::io::Error::other("ENOSPC"),
    };
    let gone = || Err(super::super::SendStall::ConsumerGone.into_error());
    let e = settle(gone(), Err(enospc()), true).err().unwrap();
    assert!(matches!(e, Error::IoError { .. }), "got {e:?}");
    // The consumer healthy: the producer's own failure stands.
    let e = settle(Err(Error::DecryptFailed), Err(enospc()), false)
        .err()
        .unwrap();
    assert!(matches!(e, Error::DecryptFailed), "got {e:?}");
}

// An `apply` write error may be the latched writeback failure of an earlier span: the
// dropped sink must not flush those spans' Finished records.
#[test]
fn a_failed_write_does_not_persist_earlier_finished_records() {
    retry_inside_flush_window(a_failed_write_does_not_persist_earlier_finished_records_case);
}

// One attempt; `false` when the periodic persist ran first (inconclusive).
fn a_failed_write_does_not_persist_earlier_finished_records_case() -> bool {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("out.iso");
    std::fs::write(&iso, vec![0u8; 8192]).unwrap();
    let mapfile_path = dir.path().join("out.iso.mapfile");
    let mut mf = Mapfile::create(&mapfile_path, 8192, "vTEST").unwrap();
    mf.record(0, 8192, SectorStatus::NonTrimmed).unwrap();
    mf.flush().unwrap();
    let (mut sink, _shared) = PatchSink::new(&iso, mf, true, None).unwrap();
    let read_only = std::fs::File::open(&iso).unwrap();
    sink.out.file = libfreemkv::io::WritebackFile::new(read_only).unwrap();
    sink.out.map.set_disc_hash(&"ab".repeat(20));
    sink.out.map.flush().unwrap();
    let fresh = std::time::Instant::now();
    sink.out
        .map
        .record(0, 2048, SectorStatus::Finished)
        .unwrap();
    let r = sink.apply(PatchItem::Recovered {
        pos: 2048,
        buf: vec![7u8; 2048],
    });
    if fresh.elapsed() >= std::time::Duration::from_millis(900) {
        return false; // inconclusive
    }
    assert!(r.is_err(), "a write to a read-only handle must fail");
    drop(sink);
    let reloaded = Mapfile::load(&mapfile_path).unwrap();
    assert!(
        reloaded.ranges_with(&[SectorStatus::Finished]).is_empty(),
        "a failed write left earlier, possibly lost, spans persisted Finished"
    );
    true
}

// A timing-guarded case retries rather than passing silently on a slow runner.
fn retry_inside_flush_window(case: fn() -> bool) {
    assert!(
        (0..5).any(|_| case()),
        "no attempt stayed inside the mapfile's flush window"
    );
}

// R3: a failed `sync_all` means the recovered data is not durable, so the dropped
// sink must not flush a Finished record for it.
#[test]
fn sync_failure_on_close_does_not_persist_finished() {
    retry_inside_flush_window(sync_failure_on_close_does_not_persist_finished_case);
}

// One attempt; `false` when the periodic persist ran first (inconclusive).
fn sync_failure_on_close_does_not_persist_finished_case() -> bool {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("out.iso");
    std::fs::write(&iso, vec![0u8; 4096]).unwrap();
    let mapfile_path = dir.path().join("out.iso.mapfile");
    let mut mf = Mapfile::create(&mapfile_path, 4096, "vTEST").unwrap();
    mf.record(0, 4096, SectorStatus::NonTrimmed).unwrap();
    mf.flush().unwrap();

    let (mut sink, _shared) = PatchSink::new(&iso, mf, true, None).unwrap();
    sink.out.map.set_disc_hash(&"ab".repeat(20));
    sink.out.map.flush().unwrap();
    let fresh = std::time::Instant::now();
    sink.apply(PatchItem::Recovered {
        pos: 0,
        buf: vec![7u8; 2048],
    })
    .unwrap();
    if fresh.elapsed() >= std::time::Duration::from_millis(900) {
        return false; // the 1 s periodic persist already ran: inconclusive
    }
    let halt = libfreemkv::halt::Halt::new();
    halt.cancel();
    sink.out.file.set_halt(halt);
    assert!(sink.close().is_err(), "sync_all must fail under a halt");

    let reloaded = Mapfile::load(&mapfile_path).unwrap();
    assert!(
        reloaded.ranges_with(&[SectorStatus::Finished]).is_empty(),
        "a non-durable sector must not be recorded Finished"
    );
    true
}

// A sink abandoned by teardown writes nothing more: a later owner (the end-of-copy rename)
// may already have changed the image.
#[test]
fn a_disowned_patch_sink_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    std::fs::write(&iso, vec![7u8; 4 * 2048]).unwrap();
    let map =
        mapfile::Mapfile::create(&mapfile::mapfile_path_for(&iso), 4 * 2048, "vTEST").unwrap();
    let disown = map.disown_handle();
    let (mut sink, _) = PatchSink::new(&iso, map, true, None).unwrap();
    disown.disown();
    let flow = sink
        .apply(PatchItem::Recovered {
            pos: 2048,
            buf: vec![1u8; 2048],
        })
        .unwrap();
    assert!(matches!(flow, Flow::Stop));
    drop(sink);
    assert!(std::fs::read(&iso).unwrap().iter().all(|&b| b == 7));
}

// Sectors left out of a pass (an unsettled rename undo's) stay bad but are not its work: once
// the rest is recovered the bar is full.
#[test]
fn skipped_damage_does_not_hold_the_bar_short() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("out.iso");
    std::fs::write(&iso, vec![0u8; 8 * 2048]).unwrap();
    let mut map = Mapfile::create(&dir.path().join("out.map"), 8 * 2048, "test").unwrap();
    map.record(0, 8 * 2048, mapfile::SectorStatus::Finished)
        .unwrap();
    map.record(2048, 2048, mapfile::SectorStatus::NonTrimmed)
        .unwrap();
    let (mut sink, shared) = PatchSink::new(&iso, map, true, None).unwrap();
    sink.publish_now();
    let done = std::sync::Mutex::new(None);
    let reporter = |e: &libfreemkv::Event<'_>| {
        if let libfreemkv::Event::Pass(p) = e {
            *done.lock().unwrap() = Some((p.work_done, p.work_total));
        }
    };
    let opts = PatchOptions::for_patch_pass(true, Some(&reporter), None);
    let state = PatchLoopState {
        skipped: 2048,
        ..PatchLoopState::new(0, 1, 3 * 2048)
    };
    let disc = guard_disc(8);
    report_patch_progress(
        disc.titles.first(),
        &state,
        &opts,
        8 * 2048,
        &shared,
        &EngineHalt::legacy(None),
    );
    assert_eq!(*done.lock().unwrap(), Some((3 * 2048, 3 * 2048)));
}

fn sink_over(dir: &std::path::Path) -> (PatchSink, Arc<Mutex<SharedPatchState>>) {
    let iso = dir.join("out.iso");
    std::fs::write(&iso, vec![0u8; 8192]).unwrap();
    let map = Mapfile::create(&dir.join("out.map"), 8192, "test").unwrap();
    PatchSink::new(&iso, map, true, None).unwrap()
}

fn good_bytes(shared: &Mutex<SharedPatchState>) -> u64 {
    lock_snapshot(shared).stats.bytes_good
}

#[test]
fn the_snapshot_follows_the_map_when_published() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, shared) = sink_over(dir.path());
    assert_eq!(good_bytes(&shared), 0);
    sink.out
        .map
        .record(0, 2048, SectorStatus::Finished)
        .unwrap();
    assert_eq!(good_bytes(&shared), 0, "recording alone does not publish");
    sink.publish_now();
    assert_eq!(good_bytes(&shared), 2048);
}

#[test]
fn republishing_is_throttled_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, shared) = sink_over(dir.path());
    sink.out
        .map
        .record(0, 2048, SectorStatus::Finished)
        .unwrap();
    sink.republish(false);
    assert_eq!(good_bytes(&shared), 2048, "the first one publishes");
    sink.out
        .map
        .record(2048, 2048, SectorStatus::Finished)
        .unwrap();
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
    sink.out.persist_every = std::time::Duration::ZERO;
    assert!(sink.out.map.persist_due_after(sink.out.persist_every));
    let item = PatchItem::Recovered {
        pos: 0,
        buf: vec![0u8; 2048],
    };
    assert!(sink.apply(item).is_ok());
}

// Durability over an in-memory image, whose `durable` copy is what a crash would keep.
fn mem_patch_sink(
    dir: &std::path::Path,
    total: u64,
) -> (
    PatchSink<crate::recovery::test_images::MemImage>,
    crate::recovery::test_images::MemImage,
) {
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
    let (mut sink, img) = mem_patch_sink(dir.path(), 4 * 2048);
    let item = PatchItem::Recovered {
        pos: 0,
        buf: vec![0x5Au8; 2048],
    };
    sink.apply(item).unwrap();
    assert_eq!(
        img.state().syncs,
        0,
        "inside the interval nothing is synced"
    );
    sink.out.persist_every = std::time::Duration::ZERO;
    sink.apply(PatchItem::NonTrimmed {
        pos: 2048,
        len: 2048,
    })
    .unwrap();
    assert_eq!(img.state().syncs, 1);
    let mut expected = vec![0u8; 4 * 2048];
    expected[..2048].fill(0x5A);
    crate::recovery::test_images::assert_crash_safe(&map_path, &img, &expected);
    let on_disk = Mapfile::load(&map_path).unwrap();
    assert_eq!(
        on_disk.ranges_with(&[SectorStatus::Finished]),
        vec![(0, 2048)]
    );
}

// A crash after any recovered span finds only durable spans Finished; close syncs the rest.
#[test]
fn a_patch_crash_after_any_item_finds_no_finished_range_without_its_data() {
    let dir = tempfile::tempdir().unwrap();
    let map_path = dir.path().join("out.map");
    let (mut sink, img) = mem_patch_sink(dir.path(), 8 * 2048);
    let mut expected = vec![0u8; 8 * 2048];
    for i in 0..8u64 {
        if i == 3 {
            sink.out.persist_every = std::time::Duration::ZERO;
        }
        let buf = vec![i as u8 + 1; 2048];
        let at = (i * 2048) as usize..((i + 1) * 2048) as usize;
        expected[at].copy_from_slice(&buf);
        sink.apply(PatchItem::Recovered { pos: i * 2048, buf })
            .unwrap();
        crate::recovery::test_images::assert_crash_safe(&map_path, &img, &expected);
    }
    sink.close().unwrap();
    assert!(img.state().durable == expected);
    assert_eq!(
        Mapfile::load(&map_path).unwrap().stats().bytes_good,
        8 * 2048
    );
}

// A publish rebuilds the drilldown only when the damage moved; the stats always follow.
#[test]
fn a_publish_rebuilds_the_damage_view_only_when_damage_changed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, _img) = mem_patch_sink(dir.path(), 4 * 2048);
    let shared = Arc::clone(&sink.shared);
    let damage = |s: &Mutex<SharedPatchState>| lock_snapshot(s).damage_in_scope;
    sink.out
        .map
        .record_unpersisted(2048, 2048, SectorStatus::NonTrimmed)
        .unwrap();
    sink.publish_now();
    assert_eq!(damage(&shared), 2048, "new damage rebuilds the view");
    lock_snapshot(&shared).damage_in_scope = 7;
    sink.out
        .map
        .record_unpersisted(0, 2048, SectorStatus::Finished)
        .unwrap();
    sink.publish_now();
    assert_eq!(damage(&shared), 7, "unchanged damage keeps the view");
    assert_eq!(good_bytes(&shared), 2048, "the stats still follow");
    sink.out
        .map
        .record_unpersisted(2048, 2048, SectorStatus::Finished)
        .unwrap();
    sink.publish_now();
    assert_eq!(damage(&shared), 0, "recovered damage rebuilds it");
}

// A recovered span whose write fails part-way disowns the map: neither it nor the span
// recovered before it, whose bytes were never synced, reaches the map on disk as Finished.
#[test]
fn a_partial_patch_write_leaves_no_unsynced_range_finished() {
    let dir = tempfile::tempdir().unwrap();
    let (mut sink, img) = mem_patch_sink(dir.path(), 4 * 2048);
    let item = |pos| PatchItem::Recovered {
        pos,
        buf: vec![0x5Au8; 2048],
    };
    sink.apply(item(0)).unwrap();
    assert_eq!(img.state().syncs, 0, "the first span is not durable yet");
    img.state().fail_after = Some(100);
    assert!(sink.apply(item(2048)).is_err());
    drop(sink);
    let on_disk = Mapfile::load(&dir.path().join("out.map")).unwrap();
    assert!(on_disk.ranges_with(&[SectorStatus::Finished]).is_empty());
}

// A fresh directory holding an image of `image` and a map built by `mark` over all-Finished.
fn scratch_patch(
    disc: &libfreemkv::Disc,
    image: &[u8],
    mark: impl FnOnce(&mut mapfile::Mapfile),
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("disc.iso");
    let full = disc.capacity_bytes;
    let mut map = mapfile::Mapfile::create(&disc.mapfile_for(&iso), full, "vTEST").unwrap();
    map.record(0, full, mapfile::SectorStatus::Finished)
        .unwrap();
    mark(&mut map);
    map.flush().unwrap();
    std::fs::write(&iso, image).unwrap();
    (dir, iso)
}

fn bad_at(map: &mut mapfile::Mapfile, lbas: &[u32]) {
    for &lba in lbas {
        map.record(lba as u64 * 2048, 2048, mapfile::SectorStatus::NonTrimmed)
            .unwrap();
    }
}

// A reader that answers every read with `fill`, after `before`, which may fail it.
struct Scripted<F: FnMut(u32, u16) -> Option<Error>> {
    fill: u8,
    before: F,
}

impl<F: FnMut(u32, u16) -> Option<Error> + Send> libfreemkv::sector::SectorSource for Scripted<F> {
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> std::result::Result<usize, libfreemkv::Error> {
        if let Some(e) = (self.before)(lba, count) {
            return Err(e);
        }
        let n = count as usize * 2048;
        buf[..n].fill(self.fill);
        Ok(n)
    }
}

fn sense_error(lba: u32, sense_key: u8, asc: u8) -> Error {
    Error::DiscRead {
        sector: lba as u64,
        status: Some(libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION),
        sense: Some(libfreemkv::scsi::ScsiSense {
            sense_key,
            asc,
            ascq: 0x00,
        }),
    }
}

#[test]
fn a_patch_keeps_the_excess_of_an_image_it_cannot_compare() {
    let disc = guard_disc(8);
    let (_dir, iso) = scratch_patch(&disc, &[0u8; 12 * 2048], |_| {});
    let opts = PatchOptions::for_patch_pass(true, None, None);
    patch(&disc, &mut NoReader, &iso, &opts).expect("nothing to read");
    assert_eq!(std::fs::metadata(&iso).unwrap().len(), 12 * 2048);
}

#[test]
fn patch_refuses_an_image_of_the_other_mode() {
    let run = |encrypted: bool, recorded: Option<bool>| {
        let mut disc = guard_disc(8);
        disc.encrypted = encrypted;
        let (_dir, iso) = scratch_patch(&disc, &[0x11u8; 8 * 2048], |map| {
            if let Some(raw) = recorded {
                map.set_raw(raw);
            }
            bad_at(map, &[3]);
        });
        let mut reader = Scripted {
            fill: 0x5A,
            before: |_: u32, _: u16| None,
        };
        // A raw pass (`decrypt: false`).
        let opts = PatchOptions::for_patch_pass(false, None, None);
        let r = patch(&disc, &mut reader, &iso, &opts);
        (r, std::fs::read(&iso).unwrap())
    };
    let (r, image) = run(true, Some(false));
    assert!(
        matches!(r, Err(Error::MapfileInvalid { kind: "mode" })),
        "{r:?}"
    );
    assert!(image == [0x11u8; 8 * 2048], "the image was written");
    run(false, Some(false)).0.expect("no cipher, no difference");
    run(true, None).0.expect("no recorded mode");
}

#[test]
fn a_stop_during_the_last_read_is_a_stop_without_a_reporter() {
    let disc = guard_disc(2000);
    let (_dir, iso) = scratch_patch(&disc, &vec![0u8; 2000 * 2048], |map| bad_at(map, &[100]));
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raise = flag.clone();
    let mut reader = Scripted {
        fill: 0x5A,
        before: move |_: u32, _: u16| {
            raise.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        },
    };
    let opts = PatchOptions::for_patch_pass(false, None, Some(flag));
    let out = patch(&disc, &mut reader, &iso, &opts).expect("a stop is not an error");
    assert!(out.halted);
}

// Once the image cannot be written the pass ends at the next read, not at the next recovery.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_write_ends_the_pass_at_the_next_read() {
    let disc = guard_disc(2000);
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("full.iso");
    std::os::unix::fs::symlink("/dev/full", &iso).unwrap();
    let full = disc.capacity_bytes;
    let mut map = mapfile::Mapfile::create(&disc.mapfile_for(&iso), full, "vTEST").unwrap();
    map.record(0, full, mapfile::SectorStatus::Finished)
        .unwrap();
    let dead: Vec<u32> = (0..20).map(|i| 200 + i * 20).collect();
    bad_at(&mut map, &[100]);
    bad_at(&mut map, &dead);
    map.flush().unwrap();
    drop(map);
    let mut failed = 0u32;
    let mut reader = Scripted {
        fill: 0x5A,
        before: |lba: u32, _: u16| {
            (lba != 100).then(|| {
                failed += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
                sense_error(lba, 0x03, 0x11)
            })
        },
    };
    let opts = PatchOptions::for_patch_pass(false, None, None);
    let r = patch(&disc, &mut reader, &iso, &opts);
    assert!(matches!(r, Err(Error::IoError { .. })), "{r:?}");
    assert!(failed < 20, "{failed} reads after the write failed");
}

// One pass over single bad sectors, returning every `work_done` it reported.
fn reported_work(bad: &[u32], before: impl FnMut(u32, u16) -> Option<Error> + Send) -> Vec<u64> {
    let disc = guard_disc(2000);
    let (_dir, iso) = scratch_patch(&disc, &vec![0u8; 2000 * 2048], |map| bad_at(map, bad));
    let done = std::sync::Mutex::new(Vec::new());
    let reporter = |e: &libfreemkv::Event<'_>| {
        if let libfreemkv::Event::Pass(p) = e {
            done.lock().unwrap().push(p.work_done);
        }
    };
    let mut reader = Scripted { fill: 0x5A, before };
    let opts = PatchOptions::for_patch_pass(false, Some(&reporter), None);
    patch(&disc, &mut reader, &iso, &opts).expect("the pass completes");
    done.lock().unwrap().clone()
}

#[test]
fn a_patch_pass_ends_its_bar_on_the_final_state() {
    let done = reported_work(&[100, 200], |_, _| None);
    assert_eq!(done.last(), Some(&(2 * 2048)), "{done:?}");
}

#[test]
fn progress_follows_records_held_back_by_the_cadence() {
    let done = reported_work(&[100, 200, 300], |lba, count| {
        (lba..lba + count as u32).contains(&300).then(|| {
            std::thread::sleep(std::time::Duration::from_millis(260));
            sense_error(lba, 0x03, 0x11)
        })
    });
    let seen = done.iter().filter(|&&d| d == 2 * 2048).count();
    assert!(seen >= 4, "{done:?}");
}

#[test]
fn a_patch_pass_with_no_disc_ends_wedged_not_as_damage() {
    let mut reader = FixedErrReader {
        err: |lba| sense_error(lba, 0x02, 0x3A),
        reads: 0,
    };
    let out = patch_bad_sectors("nodisc", &[100], &mut reader);
    assert!(out.wedged_exit, "a missing disc must end the pass wedged");
    assert_eq!(reader.reads, 4);
}

// One 06/28 on the first read, over a disc whose volume descriptors are `witness` and whose
// other sectors are `rest`. `witness_fails`: that many reads of the descriptors then fail with
// that sense key and ASC. Returns the result, the reads of the bad sectors and the map.
fn patch_after_unit_attention(
    witness: u8,
    rest: u8,
    witness_fails: (u32, u8, u8),
) -> (Result<PatchOutcome>, u32, Vec<(u64, u64)>) {
    struct Changed {
        witness: u8,
        rest: u8,
        witness_fails: (u32, u8, u8),
        reported: bool,
        bad_reads: u32,
    }
    impl libfreemkv::sector::SectorSource for Changed {
        fn read_sectors(
            &mut self,
            lba: u32,
            count: u16,
            buf: &mut [u8],
            _recovery: bool,
        ) -> std::result::Result<usize, libfreemkv::Error> {
            if lba == 100 || lba == 150 {
                self.bad_reads += 1;
            }
            if !std::mem::replace(&mut self.reported, true) {
                return Err(sense_error(lba, 0x06, 0x28));
            }
            let (fails, key, asc) = self.witness_fails;
            if lba == 16 && fails > 0 {
                self.witness_fails.0 -= 1;
                return Err(sense_error(lba, key, asc));
            }
            for (i, sector) in buf[..count as usize * 2048].chunks_mut(2048).enumerate() {
                let held = (16..48).contains(&(lba + i as u32));
                sector.fill(if held { self.witness } else { self.rest });
            }
            Ok(count as usize * 2048)
        }
    }
    let disc = guard_disc(200);
    let mut image = vec![0u8; 200 * 2048];
    image[16 * 2048..48 * 2048].fill(0x33);
    let (_dir, iso) = scratch_patch(&disc, &image, |map| bad_at(map, &[100, 150]));
    let mut reader = Changed {
        witness,
        rest,
        witness_fails,
        reported: false,
        bad_reads: 0,
    };
    let opts = PatchOptions::for_patch_pass(false, None, None);
    let r = patch(&disc, &mut reader, &iso, &opts);
    let map = mapfile::Mapfile::load(&disc.mapfile_for(&iso)).unwrap();
    let bad = map.ranges_with(&[mapfile::SectorStatus::NonTrimmed]);
    (r, reader.bad_reads, bad)
}

// 06/28 with another disc in the drive: nothing read from there on belongs to this image.
#[test]
fn a_changed_disc_aborts_the_patch_pass() {
    let (r, reads, bad) = patch_after_unit_attention(0x77, 0x77, (0, 0, 0));
    let e = r.expect_err("another disc");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
    assert_eq!(reads, 1);
    assert_eq!(bad, vec![(100 * 2048, 2048), (150 * 2048, 2048)]);
}

// A reset drive reports 06/28 too: with the same disc the pass goes on.
#[test]
fn a_unit_attention_with_the_same_disc_does_not_end_the_pass() {
    let (r, _, bad) = patch_after_unit_attention(0x33, 0x5A, (0, 0, 0));
    r.expect("the same disc");
    assert!(bad.is_empty(), "{bad:?}");
}

// A witness that never reads cannot vouch for the disc, and 06/28 is reported only once.
#[test]
fn a_disc_that_cannot_be_checked_after_a_change_aborts_the_pass() {
    let (r, reads, bad) = patch_after_unit_attention(0x77, 0x77, (u32::MAX, 0x03, 0x11));
    let e = r.expect_err("a disc that cannot be checked");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
    assert_eq!(reads, 1);
    assert_eq!(bad, vec![(100 * 2048, 2048), (150 * 2048, 2048)]);
}

// A drive still settling after a reset fails the check for a while: the pass waits it out,
// both for a medium error tried again and for a drive that is not ready yet.
#[test]
fn a_drive_still_settling_after_a_reset_goes_on() {
    for fails in [(2, 0x03, 0x11), (10, 0x02, 0x04)] {
        let (r, _, bad) = patch_after_unit_attention(0x33, 0x5A, fails);
        r.expect("the same disc");
        assert!(bad.is_empty(), "{fails:?}: {bad:?}");
    }
}

use crate::recovery::sweep_contract_tests::{Before, Labelled, pvd};

// A 200-sector image of the disc labelled `A`.
fn image_of_disc_a() -> Vec<u8> {
    let mut image = vec![0u8; 200 * 2048];
    image[16 * 2048..17 * 2048].copy_from_slice(&pvd(b'A'));
    image
}

// A pass for sector 100 of `image` with the disc labelled `label` in the drive. Returns the
// result, the image and what is still NonTrimmed.
fn patch_labelled(
    image: &[u8],
    label: u8,
    before: Before,
) -> (Result<PatchOutcome>, Vec<u8>, Vec<(u64, u64)>) {
    let disc = guard_disc(200);
    let (_dir, iso) = scratch_patch(&disc, image, |map| bad_at(map, &[100]));
    let mut reader = Labelled {
        label,
        sectors: 200,
        before,
    };
    let opts = PatchOptions::for_patch_pass(false, None, None);
    let r = patch(&disc, &mut reader, &iso, &opts);
    let map = mapfile::Mapfile::load(&disc.mapfile_for(&iso)).unwrap();
    let bad = map.ranges_with(&[mapfile::SectorStatus::NonTrimmed]);
    (r, std::fs::read(&iso).unwrap(), bad)
}

fn assert_another_disc_refused(before: Before) {
    let image = image_of_disc_a();
    let (r, after, bad) = patch_labelled(&image, b'B', before);
    assert!(
        matches!(
            r,
            Err(Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "{r:?}"
    );
    assert!(after == image, "the other disc's sectors reached the image");
    assert_eq!(bad, vec![(100 * 2048, 2048)]);
}

#[test]
fn a_patch_with_another_disc_in_the_drive_is_refused() {
    assert_another_disc_refused(Box::new(|_, _| None));
}

// Disc A's image with ten sectors of something else past the disc's end.
fn long_image_of_disc_a() -> Vec<u8> {
    let mut image = image_of_disc_a();
    image.resize(210 * 2048, 0x77);
    image
}

#[test]
fn another_disc_leaves_a_long_image_uncut() {
    let image = long_image_of_disc_a();
    let (r, after, _) = patch_labelled(&image, b'B', Box::new(|_, _| None));
    assert!(
        matches!(
            r,
            Err(Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "{r:?}"
    );
    assert!(after == image, "the image was changed");
}

#[test]
fn a_patch_with_nothing_to_do_checks_the_disc_before_it_cuts() {
    let image = long_image_of_disc_a();
    let run = |label: u8| {
        let disc = guard_disc(200);
        let (_dir, iso) = scratch_patch(&disc, &image, |_| {});
        let mut reader = Labelled {
            label,
            sectors: 200,
            before: Box::new(|_, _| None),
        };
        let opts = PatchOptions::for_patch_pass(false, None, None);
        let r = patch(&disc, &mut reader, &iso, &opts);
        (r, std::fs::read(&iso).unwrap())
    };
    let (r, after) = run(b'B');
    assert!(
        matches!(
            r,
            Err(Error::MapfileInvalid {
                kind: "disc-mismatch"
            })
        ),
        "{r:?}"
    );
    assert!(after == image, "the image was changed");
    let (r, after) = run(b'A');
    r.expect("the same disc");
    assert_eq!(after.len(), 200 * 2048);
}

#[test]
fn a_long_image_that_cannot_be_checked_keeps_its_excess() {
    let image = long_image_of_disc_a();
    let before: Before = Box::new(|lba, _| (lba == 16).then(|| sense_error(16, 0x03, 0x11)));
    let (r, after, bad) = patch_labelled(&image, b'A', before);
    r.expect("the pass goes on");
    assert!(bad.is_empty(), "{bad:?}");
    assert_eq!(after.len(), 210 * 2048);
}

// With its first descriptor never read, the image holds nothing that names its disc.
#[test]
fn a_patch_keeps_the_excess_when_no_descriptor_was_read() {
    let disc = guard_disc(200);
    let image = long_image_of_disc_a();
    let (_dir, iso) = scratch_patch(&disc, &image, |map| bad_at(map, &[16, 100]));
    let mut reader = Labelled {
        label: b'B',
        sectors: 200,
        before: Box::new(|_, _| None),
    };
    let opts = PatchOptions::for_patch_pass(false, None, None);
    patch(&disc, &mut reader, &iso, &opts).expect("nothing to compare");
    assert_eq!(std::fs::metadata(&iso).unwrap().len(), 210 * 2048);
}

// One dead sector among the descriptors does not hide the one that names the disc.
#[test]
fn another_disc_is_refused_beside_a_dead_descriptor_sector() {
    assert_another_disc_refused(Box::new(|lba, count| {
        (lba..lba + u32::from(count))
            .contains(&40)
            .then(|| sense_error(lba, 0x03, 0x11))
    }));
}

// A reset is told first, and says nothing of the disc.
#[test]
fn another_disc_is_refused_after_a_reported_reset() {
    let mut first = true;
    assert_another_disc_refused(Box::new(move |lba, _| {
        std::mem::take(&mut first).then(|| sense_error(lba, 0x06, 0x29))
    }));
}

#[test]
fn a_stop_during_the_last_check_of_the_disc_is_a_stop() {
    let disc = guard_disc(200);
    let mut image = vec![0u8; 200 * 2048];
    image[16 * 2048..48 * 2048].fill(0x33);
    let (_dir, iso) = scratch_patch(&disc, &image, |map| bad_at(map, &[100, 150]));
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let raise = flag.clone();
    let (mut first, mut checks) = (true, 0);
    let mut reader = Scripted {
        fill: 0x33,
        before: move |lba: u32, _: u16| {
            if std::mem::take(&mut first) {
                return Some(sense_error(lba, 0x06, 0x28));
            }
            if lba != 16 {
                return None;
            }
            checks += 1;
            if checks == 3 {
                raise.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Some(sense_error(lba, 0x03, 0x11))
        },
    };
    let opts = PatchOptions::for_patch_pass(false, None, Some(flag));
    let out = patch(&disc, &mut reader, &iso, &opts).expect("a Stop is not an error");
    assert!(out.halted);
    let map = mapfile::Mapfile::load(&disc.mapfile_for(&iso)).unwrap();
    assert_eq!(
        map.ranges_with(&[mapfile::SectorStatus::NonTrimmed]),
        vec![(100 * 2048, 2048), (150 * 2048, 2048)]
    );
}

// A pass whose first read reports 06/28, over descriptors of which sector 20 was never read.
fn patch_with_part_of_the_descriptors(
    fill: u8,
    sector_20_dead: bool,
) -> (Result<PatchOutcome>, Vec<(u64, u64)>) {
    let disc = guard_disc(200);
    let mut image = vec![0u8; 200 * 2048];
    image[16 * 2048..48 * 2048].fill(0x33);
    let (_dir, iso) = scratch_patch(&disc, &image, |map| bad_at(map, &[20, 100, 150]));
    let mut first = true;
    let mut reader = Scripted {
        fill,
        before: move |lba: u32, count: u16| {
            if std::mem::take(&mut first) {
                return Some(sense_error(lba, 0x06, 0x28));
            }
            (sector_20_dead && (lba..lba + u32::from(count)).contains(&20))
                .then(|| sense_error(lba, 0x03, 0x11))
        },
    };
    let opts = PatchOptions::for_patch_pass(false, None, None);
    let r = patch(&disc, &mut reader, &iso, &opts);
    let map = mapfile::Mapfile::load(&disc.mapfile_for(&iso)).unwrap();
    (r, map.ranges_with(&[mapfile::SectorStatus::NonTrimmed]))
}

#[test]
fn a_changed_disc_is_noticed_with_part_of_the_descriptors() {
    let (r, _) = patch_with_part_of_the_descriptors(0x77, false);
    let e = r.expect_err("another disc");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
}

#[test]
fn a_pass_over_many_small_ranges_reports_at_its_cadence() {
    let bad: Vec<u32> = (0..20).map(|i| 100 + 20 * i).collect();
    let t0 = std::time::Instant::now();
    let done = reported_work(&bad, |_, _| None);
    let elapsed = t0.elapsed();
    assert!(
        done.len() as u128 <= 3 + elapsed.as_millis() / 250,
        "{} reports in {elapsed:?}",
        done.len()
    );
}

#[test]
fn a_scoped_patch_lists_only_its_own_damage() {
    let mut disc = guard_disc(200);
    let mut title = libfreemkv::DiscTitle::empty();
    title.extents = vec![libfreemkv::disc::Extent {
        start_lba: 0,
        sector_count: 200,
    }];
    disc.titles = vec![title];
    let (_dir, iso) = scratch_patch(&disc, &vec![0u8; 200 * 2048], |map| {
        bad_at(map, &[100, 150])
    });
    let listed = std::sync::Mutex::new(Vec::new());
    let reporter = |e: &libfreemkv::Event<'_>| {
        if let libfreemkv::Event::Pass(p) = e {
            listed.lock().unwrap().push(p.located.num_ranges);
        }
    };
    let mut reader = Scripted {
        fill: 0x5A,
        before: |lba: u32, _: u16| Some(sense_error(lba, 0x03, 0x11)),
    };
    let opts = PatchOptions::for_patch_pass(false, Some(&reporter), None);
    patch_titled(
        &disc,
        &mut reader,
        &iso,
        &opts,
        &EngineHalt::legacy(None),
        None,
        Some(&[(100 * 2048, 2048)]),
    )
    .expect("the pass completes");
    let listed = listed.lock().unwrap();
    assert!(!listed.is_empty());
    assert!(listed.iter().all(|&n| n == 1), "{listed:?}");
}

#[test]
fn a_patch_with_the_same_disc_recovers() {
    let (r, _, bad) = patch_labelled(&image_of_disc_a(), b'A', Box::new(|_, _| None));
    r.expect("the same disc");
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn descriptors_that_do_not_read_prove_no_other_disc() {
    let before: Before = Box::new(|lba, count| {
        (lba < 48 && lba + u32::from(count) > 16).then(|| sense_error(lba, 0x03, 0x11))
    });
    let (r, _, bad) = patch_labelled(&image_of_disc_a(), b'B', before);
    r.expect("no other disc proven");
    assert!(bad.is_empty(), "{bad:?}");
}

fn first_read_reports_a_change() -> Before {
    let mut first = true;
    Box::new(move |lba, _| std::mem::take(&mut first).then(|| sense_error(lba, 0x06, 0x28)))
}

#[test]
fn a_change_reported_on_the_first_read_with_another_disc_aborts() {
    let (r, _, _) = patch_labelled(&image_of_disc_a(), b'B', first_read_reports_a_change());
    let e = r.expect_err("another disc");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
}

#[test]
fn a_change_reported_on_the_first_read_with_the_same_disc_goes_on() {
    let mut image = image_of_disc_a();
    image[17 * 2048..48 * 2048].fill(0x5A);
    let (r, _, bad) = patch_labelled(&image, b'A', first_read_reports_a_change());
    r.expect("the same disc");
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn a_dead_descriptor_does_not_fail_the_check() {
    let (r, bad) = patch_with_part_of_the_descriptors(0x33, true);
    r.expect("the same disc");
    assert_eq!(bad, vec![(20 * 2048, 2048)]);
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
    let mut iso = pvd(b'A');
    iso[0] = 255;
    assert!(!names_volume(16, &iso), "the set terminator");
    iso[0] = 0;
    assert!(!names_volume(16, &iso), "a boot record");
    iso[0] = 2;
    assert!(names_volume(16, &iso), "a supplementary descriptor");
}

// An image that cannot be read is not checked against the disc, and the log says so. A
// directory opens and then fails its read, for any user.
#[cfg(unix)]
#[test]
fn an_image_whose_descriptors_cannot_be_read_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.iso");
    std::fs::create_dir(&path).unwrap();
    let total = 200 * 2048u64;
    let mut map = mapfile::Mapfile::create(&dir.path().join("image.map"), total, "t").unwrap();
    map.record(0, total, mapfile::SectorStatus::Finished)
        .unwrap();
    let mut reader = Labelled {
        label: b'B',
        sectors: 200,
        before: Box::new(|_, _| None),
    };
    let text = crate::recovery::sweep_contract_tests::logged(|| {
        refuse_another_disc(&path, &map, &mut reader, &EngineHalt::legacy(None), false)
            .expect("the pass goes on");
    });
    assert!(
        text.contains("volume descriptors could not be read"),
        "{text}"
    );
}

// An image that cannot be read cannot vouch for a disc after a 06/28.
#[test]
fn a_change_is_not_ignored_when_the_image_cannot_be_checked() {
    let image = image_of_disc_a();
    FAIL_WITNESS.set(2);
    let (r, after, bad) = patch_labelled(&image, b'B', first_read_reports_a_change());
    FAIL_WITNESS.set(0);
    let e = r.expect_err("a disc that cannot be checked");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
    assert!(after == image, "the other disc's sectors reached the image");
    assert_eq!(bad, vec![(100 * 2048, 2048)]);
}

// A 06/28 on the first read, then a bus that is lost for the reads numbered `lost`.
fn reset_then_bus_lost(lost: std::ops::RangeInclusive<u32>) -> Before {
    let mut read = 0u32;
    Box::new(move |lba, _| {
        read += 1;
        if read == 1 {
            return Some(sense_error(lba, 0x06, 0x28));
        }
        lost.contains(&read).then_some(Error::ScsiError {
            opcode: libfreemkv::scsi::SCSI_READ_10,
            status: libfreemkv::scsi::SCSI_STATUS_TRANSPORT_FAILURE,
            sense: None,
        })
    })
}

#[test]
fn a_bus_lost_while_a_changed_disc_is_checked_ends_the_pass() {
    let image = image_of_disc_a();
    let (r, after, bad) = patch_labelled(&image, b'B', reset_then_bus_lost(2..=3));
    let e = r.expect_err("a disc that may have been changed");
    assert!(e.is_scsi_transport_failure(), "{e:?}");
    assert!(after == image, "the other disc's sectors reached the image");
    assert_eq!(bad, vec![(100 * 2048, 2048)]);
}

// One lost reply looks like a lost bus: asked again, the disc shows itself.
#[test]
fn a_changed_disc_is_found_after_one_lost_reply() {
    let image = image_of_disc_a();
    let (r, after, _) = patch_labelled(&image, b'B', reset_then_bus_lost(2..=2));
    let e = r.expect_err("another disc");
    assert_eq!(e.code(), libfreemkv::error::E_SCSI_ERROR, "{e:?}");
    assert!(after == image, "the other disc's sectors reached the image");
}

// A passing fault after a reset does not fail the same disc's pass.
#[test]
fn one_lost_reply_after_a_reset_does_not_end_the_same_disc_s_pass() {
    let mut image = image_of_disc_a();
    image[17 * 2048..48 * 2048].fill(0x5A);
    let (r, _, bad) = patch_labelled(&image, b'A', reset_then_bus_lost(2..=2));
    r.expect("the same disc");
    assert!(bad.is_empty(), "{bad:?}");
}

// A Stop that drops the count of undecryptable units must drop their data too: kept without its
// count, the unit would read as good for ever.
#[test]
fn a_count_dropped_by_a_stop_takes_its_data_with_it() {
    use crate::recovery::{BufPool, send_bounded, stall_fixtures::Gate};
    use libfreemkv::io::pipeline::WRITE_THROUGH_DEPTH;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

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

// A Stop that gives up on the output reports the undecryptable units of the map it last saved.
#[test]
fn a_stopped_patch_on_an_abandoned_output_reports_the_blanked_units_it_saved() {
    let disc = guard_disc(2000);
    let (_dir, iso) = scratch_patch(&disc, &vec![0u8; 2000 * 2048], |map| bad_at(map, &[100]));
    let op = libfreemkv::halt::Halt::new();
    let stop = op.clone();
    let mut reader = Scripted {
        fill: 0x5A,
        before: move |_: u32, _: u16| {
            stop.cancel();
            None
        },
    };
    let halt = crate::EngineHalt::new(&op, None);
    let opts = PatchOptions::for_patch_pass(false, None, None);
    crate::recovery::FIRST_BLANKED.set(40);
    crate::recovery::TEARDOWN_ERROR.set(Some(|| Error::Halted));
    let out = patch_titled(&disc, &mut reader, &iso, &opts, &halt, None, None);
    crate::recovery::FIRST_BLANKED.set(0);
    crate::recovery::TEARDOWN_ERROR.set(None);
    let out = out.expect("a stop is not an error");
    assert!(out.halted);
    assert_eq!(halt.blanked(), 40);
}
