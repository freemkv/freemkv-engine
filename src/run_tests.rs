use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

// A synthetic all-zero SectorSource (hard rule #2: no live drive). Reports a
// fixed capacity and fills every requested read with zeros, always
// succeeding — the clean-disc happy path for the sweep dispatch.
struct ZeroReader {
    capacity: u32,
}

impl libfreemkv::SectorSource for ZeroReader {
    fn read_sectors(
        &mut self,
        _lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::Result<usize> {
        let n = ((count as usize) * 2048).min(buf.len());
        buf[..n].fill(0);
        // BYTES, per `SectorSource::read_sectors`' contract — not `count`.
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        self.capacity
    }
}

/// The double must honour the contract it stands in for:
/// `SectorSource::read_sectors` returns the number of BYTES written into
/// `buf`. This one filled `count * 2048` bytes and returned `count`.
#[test]
fn the_zero_reader_returns_a_byte_count_like_the_trait_says() {
    use libfreemkv::SectorSource as _;
    let mut buf = vec![0u8; 4 * 2048];
    let mut zero = ZeroReader { capacity: 64 };
    assert_eq!(
        zero.read_sectors(0, 4, &mut buf, false).unwrap(),
        8192,
        "4 sectors is 8192 BYTES"
    );
}

// Counts progress ticks and log lines so a test can assert the bridge fired.
#[derive(Default)]
struct CountingSink {
    ticks: AtomicUsize,
    logs: AtomicUsize,
}
impl Sink for CountingSink {
    fn log(&self, _l: Level, _m: &str) {
        self.logs.fetch_add(1, Ordering::Relaxed);
    }
    fn progress(&self, _p: &Progress) {
        self.ticks.fetch_add(1, Ordering::Relaxed);
    }
}

// A minimal unencrypted disc fixture sized to `sectors`.
fn clean_disc(sectors: u32) -> libfreemkv::Disc {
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

#[test]
fn single_pass_recovers_a_clean_synthetic_disc_to_iso() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("out.iso");

    let sectors = 256u32;
    let disc = clean_disc(sectors);
    let mut reader = ZeroReader { capacity: sectors };
    let sink = CountingSink::default();
    let job = Job::new("disc:///dev/null", iso.to_string_lossy());

    let result = recover_to_iso(&disc, &mut reader, &iso, &job, &sink)
        .expect("clean single-pass recovery should succeed");

    // The whole disc was readable → complete, all bytes good, nothing bad.
    assert_eq!(result.bytes_total, sectors as u64 * 2048);
    assert_eq!(result.bytes_good, sectors as u64 * 2048);
    assert_eq!(result.bytes_unreadable, 0);
    assert!(result.complete);
    assert!(!result.halted);
    // The engine logged the recovery start (the bridge/sink is wired).
    assert!(sink.logs.load(Ordering::Relaxed) >= 1);
}

// Exercises the WATCHER, not the check-before-starting: a sink that stays uncancelled for
// the first few polls, so only a live watcher (not the entry check) can set the halt flag.
#[test]
fn a_cancel_raised_after_the_work_starts_is_still_observed() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct LateCancelSink {
        asks: AtomicUsize,
    }
    impl Sink for LateCancelSink {
        fn should_cancel(&self) -> bool {
            // False on the first ask (the pre-start check), true after —
            // so passing this REQUIRES the polling watcher to run.
            self.asks.fetch_add(1, Ordering::Relaxed) > 0
        }
    }

    let sink = LateCancelSink {
        asks: AtomicUsize::new(0),
    };
    let observed = with_cancel_watcher(&sink, |halt| {
        // Give the watcher time to poll at least once (every 100 ms); the
        // loop returns the instant the flag goes up, costing nothing on the
        // happy path. This is a liveness backstop, not a timing measurement.
        for _ in 0..400 {
            if halt.load(std::sync::atomic::Ordering::Relaxed) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        false
    });
    assert!(
        observed,
        "the watcher never set the halt flag — a cancel raised after start \
             would be lost"
    );
}

#[test]
fn cancel_via_sink_halts_recovery() {
    // A sink cancelled before the call: the pre-start check halts it. The watcher and
    // `report`'s return are pinned by their own tests.
    struct CancelSink;
    impl Sink for CancelSink {
        fn should_cancel(&self) -> bool {
            true
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("c.iso");
    let sectors = 4096u32;
    let disc = clean_disc(sectors);
    let mut reader = ZeroReader { capacity: sectors };
    let job = Job::new("disc:///dev/null", iso.to_string_lossy());
    let r = recover_to_iso(&disc, &mut reader, &iso, &job, &CancelSink)
        .expect("a cancelled rip halts, it does not error");
    // Assert the actual property: `is_ok()` alone passed even if
    // should_cancel was never consulted. NOT asserting byte counts —
    // wiring a halt token would legitimately change them.
    assert!(r.halted, "a cancelling sink must halt the rip");
    assert!(!r.complete, "a halted rip is not complete");
}

// `sectors_bad` must count DAMAGE, not un-swept territory: deriving it from
// `bytes_pending_total` made a flawless disc report ~12M bad sectors on the first tick.
#[test]
fn a_clean_disc_reports_no_bad_sectors_while_the_sweep_is_still_running() {
    #[derive(Default)]
    struct Captured(std::sync::Mutex<Vec<u64>>);
    impl Sink for Captured {
        fn progress(&self, p: &Progress) {
            self.0.lock().unwrap().push(p.sectors_bad);
        }
    }

    let sink = Captured::default();
    let bridge = ProgressBridge::new(&sink);

    // One tick, early in a 25 GB sweep of an undamaged disc: nothing read
    // yet is NOT damage. `bytes_retryable_total` and
    // `bytes_unreadable_total` are both zero because nothing has failed.
    let disc = 25u64 * 1024 * 1024 * 1024;
    bridge.report_at(
        std::time::Instant::now(),
        &libfreemkv::progress::PassProgress {
            kind: libfreemkv::progress::PassKind::Sweep,
            work_done: 4096,
            work_total: disc,
            bytes_good_total: 4096,
            bytes_unreadable_total: 0,
            bytes_pending_total: disc - 4096, // the un-swept remainder
            bytes_retryable_total: 0,
            bytes_total_disc: disc,
            disc_duration_secs: None,
            bytes_bad_in_main_title: 0,
            main_title_duration_secs: None,
            main_title_size_bytes: None,
            located: libfreemkv::progress::LocatedProgress::default(),
        },
    );

    assert_eq!(
        sink.0.lock().unwrap().as_slice(),
        &[0],
        "a disc with nothing wrong reported bad sectors purely because the \
             sweep had not finished yet"
    );
}

// ...and it must COUNT the damage once there is some: the companion test uses an all-zero
// `PassProgress`, where `/`, `%` and `*` by 2048 all agree on `0`.
#[test]
fn sectors_bad_converts_bad_bytes_into_a_sector_count() {
    #[derive(Default)]
    struct Captured(std::sync::Mutex<Vec<u64>>);
    impl Sink for Captured {
        fn progress(&self, p: &Progress) {
            self.0.lock().unwrap().push(p.sectors_bad);
        }
    }

    let sink = Captured::default();
    let bridge = ProgressBridge::new(&sink);

    // 4096 unreadable + 2952 retryable = 7048 bytes, deliberately NOT a
    // multiple of 2048, so `/`, `%` and `*` all give different answers
    // (4 vs 904 vs an overflow-saturated absurdity).
    bridge.report_at(
        std::time::Instant::now(),
        &libfreemkv::progress::PassProgress {
            kind: libfreemkv::progress::PassKind::Sweep,
            work_done: 1_000_000,
            work_total: 25 * 1024 * 1024 * 1024,
            bytes_good_total: 1_000_000,
            bytes_unreadable_total: 4096,
            bytes_pending_total: 8192,
            bytes_retryable_total: 2952,
            bytes_total_disc: 25 * 1024 * 1024 * 1024,
            disc_duration_secs: None,
            bytes_bad_in_main_title: 0,
            main_title_duration_secs: None,
            main_title_size_bytes: None,
            located: libfreemkv::progress::LocatedProgress::default(),
        },
    );

    assert_eq!(
        sink.0.lock().unwrap().as_slice(),
        &[4],
        "7048 bad bytes is 4 bad sectors, a partly bad sector is bad: unreadable \
             and retryable are summed, then converted once"
    );
}

// The watcher is woken when the work ends: a quick call must not wait out a poll interval.
#[test]
fn a_finished_call_returns_without_waiting_for_the_next_poll() {
    struct NeverCancel;
    impl Sink for NeverCancel {}
    let t0 = std::time::Instant::now();
    // Each call outlives the watcher's first poll, so the watcher is asleep when it ends.
    for _ in 0..10 {
        with_cancel_watcher(&NeverCancel, |_halt| {
            std::thread::sleep(std::time::Duration::from_millis(5))
        });
    }
    let took = t0.elapsed();
    assert!(
        took < std::time::Duration::from_millis(800),
        "10 short calls took {took:?}: each waited out the watcher's 100 ms sleep"
    );
}

fn tick(kind: libfreemkv::progress::PassKind, done: u64) -> libfreemkv::progress::PassProgress {
    libfreemkv::progress::PassProgress {
        kind,
        work_done: done,
        work_total: 1 << 40,
        bytes_good_total: done,
        bytes_unreadable_total: 0,
        bytes_pending_total: 0,
        bytes_retryable_total: 0,
        bytes_total_disc: 1 << 40,
        disc_duration_secs: None,
        bytes_bad_in_main_title: 0,
        main_title_duration_secs: None,
        main_title_size_bytes: None,
        located: libfreemkv::progress::LocatedProgress::default(),
    }
}

// Patch passes read in bursts: their displayed speed uses the fixed 10 s window, while
// the steady sweep's window has grown (to 20 s at 120 s), diluting the same burst.
#[test]
fn patch_passes_show_a_burst_over_the_fixed_window() {
    use libfreemkv::progress::PassKind;
    #[derive(Default)]
    struct Speeds(std::sync::Mutex<Vec<u64>>);
    impl Sink for Speeds {
        fn progress(&self, p: &Progress) {
            self.0.lock().unwrap().push(p.speed_bps);
        }
    }
    let mib = 1024 * 1024;
    let last_speed = |kind: PassKind| {
        let sink = Speeds::default();
        let bridge = ProgressBridge::new(&sink);
        let t0 = std::time::Instant::now();
        for (secs, done) in [(0, 0), (100, 0), (112, 0), (120, 100 * mib)] {
            bridge.report_at(t0 + std::time::Duration::from_secs(secs), &tick(kind, done));
        }
        let last = *sink.0.lock().unwrap().last().unwrap();
        last / mib
    };
    let scrape = PassKind::Scrape { reverse: false };
    assert_eq!(
        last_speed(scrape),
        12,
        "100 MiB over the last 8 s of a 10 s window"
    );
    assert_eq!(last_speed(PassKind::Sweep), 5, "100 MiB over a 20 s window");
    let trim = PassKind::Trim { reverse: false };
    assert_eq!(
        last_speed(trim),
        12,
        "a trim pass uses the fixed window too"
    );
}

#[test]
fn every_pass_kind_reports_its_stable_key() {
    use libfreemkv::progress::PassKind;
    #[derive(Default)]
    struct Keys(std::sync::Mutex<Vec<String>>);
    impl Sink for Keys {
        fn progress(&self, p: &Progress) {
            self.0.lock().unwrap().push(p.pass.to_string());
        }
    }
    for (kind, key) in [
        (PassKind::Sweep, "sweep"),
        (PassKind::Scrape { reverse: false }, "patch-scrape"),
        (PassKind::Trim { reverse: true }, "patch-trim"),
        (PassKind::Mux, "mux"),
        (PassKind::Verify, "verify"),
        (PassKind::Extract, "extract"),
    ] {
        let sink = Keys::default();
        let bridge = ProgressBridge::new(&sink);
        bridge.report_at(std::time::Instant::now(), &tick(kind, 0));
        assert_eq!(*sink.0.lock().unwrap(), [key]);
    }
}

// `report`'s return is the library's keep-going flag: false exactly when the sink cancels.
// A Stop the Sink raises at a progress tick halts the recovery before another tick (the
// run's halt polls `should_cancel()`), not a watcher poll later.
#[test]
fn a_cancel_raised_at_a_progress_tick_halts_before_the_next_tick() {
    #[derive(Default)]
    struct StopAtFirstTick {
        ticks: AtomicUsize,
    }
    impl Sink for StopAtFirstTick {
        fn progress(&self, _p: &Progress) {
            self.ticks.fetch_add(1, Ordering::SeqCst);
        }
        fn should_cancel(&self) -> bool {
            self.ticks.load(Ordering::SeqCst) > 0
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("t.iso");
    let sectors = 1 << 16;
    let disc = clean_disc(sectors);
    let mut reader = ZeroReader { capacity: sectors };
    let mut job = Job::new("disc:///dev/null", iso.to_string_lossy());
    job.raw = true;
    let sink = StopAtFirstTick::default();
    let r = recover_to_iso(&disc, &mut reader, &iso, &job, &sink).unwrap();
    assert!(r.halted, "the tick's Stop halts the rip");
    assert_eq!(
        sink.ticks.load(Ordering::SeqCst),
        1,
        "no tick after the Stop"
    );
}

// A panic inside the watched call must PROPAGATE, not hang the join. The failure mode is a
// deadlock, so this runs the call on its own thread and asserts via a receive timeout.
#[test]
fn a_panic_inside_the_watched_call_propagates_instead_of_hanging() {
    struct NeverCancel;
    impl Sink for NeverCancel {}

    let (tx, rx) = std::sync::mpsc::channel();
    // The panic message is expected in the log: the hook is process-global, so swapping
    // it here would race every other test thread.
    std::thread::spawn(move || {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_cancel_watcher(&NeverCancel, |_halt| panic!("deliberate test panic"));
        }));
        let _ = tx.send(caught.is_err());
    });

    match rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(panicked) => assert!(panicked, "the panic must reach the caller"),
        Err(_) => panic!(
            "with_cancel_watcher hung: `f` panicked, the unwind skipped the \
                 `done` store, and thread::scope is joining a watcher that will \
                 never stop looping"
        ),
    }
}

// Stop must be honoured DURING a damage cooldown (3-30 s pauses that produce no progress
// ticks), not only after it. Reader fails with the NOT READY signature; assertion is
// wall-clock.
#[test]
fn cancel_is_honoured_during_a_damage_cooldown() {
    type FirstRead = std::sync::Arc<std::sync::OnceLock<std::time::Instant>>;
    struct NotReadyReader {
        capacity: u32,
        reads: usize,
        first_read: FirstRead,
    }
    impl libfreemkv::SectorSource for NotReadyReader {
        fn read_sectors(
            &mut self,
            _lba: u32,
            _count: u16,
            _buf: &mut [u8],
            _recovery: bool,
        ) -> libfreemkv::Result<usize> {
            self.reads += 1;
            self.first_read.get_or_init(std::time::Instant::now);
            Err(libfreemkv::error::Error::ScsiError {
                opcode: libfreemkv::scsi::SCSI_READ_10,
                status: libfreemkv::scsi::SCSI_STATUS_CHECK_CONDITION,
                sense: Some(libfreemkv::ScsiSense {
                    sense_key: libfreemkv::scsi::SENSE_KEY_NOT_READY,
                    asc: 0x04,
                    ascq: 0x3E,
                }),
            })
        }
        fn capacity_sectors(&self) -> u32 {
            self.capacity
        }
    }

    // NOT always-cancelled (halts before the first read) nor flip-on-2nd-ask (watcher's first
    // poll usually wins): 500 ms of wall clock, from the first read on, since getting there can
    // take a busy machine longer than that.
    struct DelayedCancelSink {
        first_read: FirstRead,
    }
    impl Sink for DelayedCancelSink {
        fn should_cancel(&self) -> bool {
            self.first_read
                .get()
                .is_some_and(|t| t.elapsed() > std::time::Duration::from_millis(500))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("cd.iso");
    let sectors = 4096u32;
    let disc = clean_disc(sectors);
    let first_read = FirstRead::default();
    let mut reader = NotReadyReader {
        capacity: sectors,
        reads: 0,
        first_read: first_read.clone(),
    };
    let mut job = Job::new("disc:///dev/null", iso.to_string_lossy());
    // Multipass, so the sweep skips on error and reaches the cooldown
    // instead of aborting at the first failed read. Multipass implies raw.
    job.mode = RipMode::Multi;
    job.raw = true;

    // ONE origin for the sink's cancel-delay and the measurement below.
    let sink = DelayedCancelSink {
        first_read: first_read.clone(),
    };
    let r = recover_to_iso(&disc, &mut reader, &iso, &job, &sink)
        .expect("a cancelled rip halts, it does not error");
    let elapsed = first_read
        .get()
        .expect("the reader was never asked")
        .elapsed();

    // The sink cancels only after 500 ms, far longer than this disc takes to sweep with no
    // pause and far shorter than the 3 s NOT_READY cooldown: being still alive to halt, after
    // exactly one read, is what shows the rip sat in the cooldown when Stop arrived.
    assert!(r.halted, "a cancelling sink must halt the rip");
    assert_eq!(
        reader.reads, 1,
        "one NOT_READY read, then the cooldown: 0 = the fixture never reached it; \
             more = the sweep read on instead of pausing"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(2500),
        "Stop waited out the cooldown: took {elapsed:?}, but a wired halt \
             token is polled every 100 ms and must break the pause"
    );
}

// Decryption is orthogonal to the read policy (EO6): a decrypting multipass job runs.
#[test]
fn a_decrypting_multipass_job_runs() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("decrypted.iso");
    let disc = clean_disc(64);
    let mut reader = ZeroReader { capacity: 64 };
    let mut job = Job::new("disc:///dev/null", iso.to_string_lossy());
    job.mode = RipMode::Multi;
    let r = recover_to_iso(&disc, &mut reader, &iso, &job, &CountingSink::default())
        .expect("a decrypting multipass recovery is allowed");
    assert!(r.complete, "{r:?}");
    assert_eq!(std::fs::metadata(&iso).unwrap().len(), 64 * 2048);
}

// A helper thread is named, returns its value, and runs on the small stack.
#[test]
fn a_small_helper_thread_is_named_and_joins_with_its_value() {
    let got = std::thread::scope(|s| {
        spawn_small(s, "freemkv-test-helper", || {
            let name = std::thread::current().name().map(str::to_owned);
            let probe = [7u8; 64 << 10];
            (name, probe.iter().map(|&b| b as u32).sum::<u32>())
        })
        .join()
        .unwrap()
    });
    assert_eq!(got.0.as_deref(), Some("freemkv-test-helper"));
    assert_eq!(got.1, 7 * (64 << 10));
}

// `recover_to_iso` says a patch pass a transport fault ended: its damage is the drive's.
#[test]
fn a_recovery_ended_by_a_dead_drive_says_so() {
    use crate::test_fixtures::{Answer, Calls, Damage, Drive, K1, bd_image, resolve};

    #[derive(Default)]
    struct Wedges {
        events: AtomicUsize,
        warnings: AtomicUsize,
    }
    impl Sink for Wedges {
        fn log(&self, level: Level, msg: &str) {
            if level == Level::Warn && msg.contains("stopped answering") {
                self.warnings.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn event(&self, e: &crate::Event<'_>) {
            use crate::{Event, RecoveryEvent};
            if let Event::Recovery(RecoveryEvent::PassDone { wedged: true, .. }) = e {
                self.events.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    let fx = bd_image(&[Some(K1)], 1);
    let scope = libfreemkv::keys::KeyScope::WholeDisc;
    let keys = resolve(&fx, scope, &[(Answer::Keydb, &[K1])], &Calls::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("o.iso");
    let (at, _) = fx.clip(0);
    let mut drive = Drive::new(&fx.img.image);
    let mut job = Job::new("disc://", iso.to_string_lossy()).with_keys(keys);
    job.mode = RipMode::Multi;
    for (damage, said) in [
        (Damage::Range(at, at + 1), 0),
        (Damage::Transport(at, at + 1), 1),
    ] {
        drive.set(damage);
        let sink = Wedges::default();
        recover_to_iso(&fx.disc, &mut drive, &iso, &job, &sink).expect("a pass");
        assert_eq!(sink.events.load(Ordering::SeqCst), said);
        assert_eq!(sink.warnings.load(Ordering::SeqCst), said);
    }
}

// A pass between files runs far past an optical drive's rate, so its speed is shown; a
// sweep's stays capped, as a mapfile replay would otherwise show.
#[test]
fn a_folder_extraction_faster_than_a_gib_a_second_shows_its_speed() {
    use libfreemkv::progress::PassKind;
    #[derive(Default)]
    struct Speeds(std::sync::Mutex<Vec<u64>>);
    impl Sink for Speeds {
        fn progress(&self, p: &Progress) {
            self.0.lock().unwrap().push(p.speed_bps);
        }
    }
    for (kind, name, want) in [
        (PassKind::Extract, "extract", 2560),
        (PassKind::Sweep, "sweep", 1024),
    ] {
        let sink = Speeds::default();
        let bridge = ProgressBridge::new(&sink);
        let t0 = std::time::Instant::now();
        for (secs, done) in [(0, 0), (10, 25u64 << 30)] {
            bridge.report_at(t0 + std::time::Duration::from_secs(secs), &tick(kind, done));
        }
        let last = *sink.0.lock().unwrap().last().unwrap();
        assert_eq!(last >> 20, want, "{name}");
    }
}
