//! Stop on the remux path (stop design v5 §4.2, §4.4, §4.5; §5.4 ET12-ET17, ET19-ET22).
//! Per spec; do not change without a spec citation proving otherwise.
//!
//! `FakeIo` scales time: a production 60 s stall window is 1 s here, so a 200 ms sleep
//! overshoot between two progress steps stays inside it. Its
//! `sync` keeps libfreemkv's `durable_sync_file` contract (LP19): it reports each piece,
//! fails `SyncTimeout` only after its window with no piece, and ends `Halted` on a cancel.

use super::tests::{Events, job, mkv, outcome, title, writes};
use super::*;
use crate::image::open_image_with;
use libfreemkv::halt::Liveness as Counter;
use libfreemkv::io::artifact_lock::lock_path as sidecar_for;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize};

const WINDOW: Duration = Duration::from_secs(1);
// §5.0 (B): "Tests assert **≤ 1 s** wall beyond the injected in-flight time."
const STOP_LATENCY: Duration = Duration::from_secs(1);
// How late a busy machine may report a stall of one `WINDOW`; the error itself is what matters.
const STALL_SLACK: Duration = Duration::from_secs(5);

#[derive(Default)]
struct SyncPlan {
    pieces: u64,
    gap: Duration,
    // Pieces completed before the flush stops making progress (`None`: never stalls).
    stall_at: Option<u64>,
    // Cancelled when the sync starts. The sync's stall window is then `STOP_LATENCY`, the
    // whole budget for the Stop to reach it, so only a Stop that never arrives times out.
    stop: Option<Halt>,
}

#[derive(Default)]
struct ReadPlan {
    // Bytes per read and the delay before each.
    chunk: usize,
    delay: Duration,
    // Bytes returned before every later read blocks until `release`.
    block_after: Option<u64>,
}

// What the folder sync after the rename does. Only Unix syncs the folder (`sync_parent`),
// so only Unix tests set `Stop` or `Fail`.
#[derive(Default)]
#[cfg_attr(not(unix), allow(dead_code))]
enum DirSync {
    #[default]
    Ok,
    // Cancels this op token, then waits for the cancel to reach the sync.
    Stop(Halt),
    Fail,
}

#[derive(Default)]
struct WritePlan {
    // Bytes accepted before every later write blocks until `release`.
    block_after: Option<u64>,
    // Reports each write whole but drops its last byte.
    short: bool,
    // Writes zeros in place of the data.
    zeros: bool,
    // How long closing the destination takes (a share flushing on close).
    slow_close: Duration,
    // The delay before each write that completes another MiB.
    delay: Duration,
}

struct FakeIo {
    timing: RemuxTiming,
    sync: SyncPlan,
    read: ReadPlan,
    write: WritePlan,
    remover: fn(&Path) -> io::Result<()>,
    toucher: fn(&std::fs::File),
    opener: fn(&Path) -> io::Result<std::fs::File>,
    dir_sync: DirSync,
    // The folder sync saw the cancel through its halt.
    dir_halted: AtomicBool,
    in_sync: AtomicBool,
    // When the sync cancelled `SyncPlan::stop`.
    sync_stopped: Mutex<Option<Instant>>,
    returned: Arc<AtomicU64>,
    release: Arc<AtomicBool>,
}

impl FakeIo {
    fn new(sync: SyncPlan, read: ReadPlan) -> Self {
        Self {
            timing: RemuxTiming {
                verify_stall: WINDOW,
                copy_stall: WINDOW,
                activity_every: Duration::from_millis(10),
                lock_beat: Duration::from_millis(10),
                cleanup_wait: Duration::from_secs(5),
            },
            sync,
            read,
            write: WritePlan::default(),
            remover: |path| std::fs::remove_file(path),
            toucher: |file| {
                let _ = file.set_modified(std::time::SystemTime::now());
            },
            opener: |path| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
            },
            dir_sync: DirSync::default(),
            dir_halted: AtomicBool::new(false),
            in_sync: AtomicBool::new(false),
            sync_stopped: Mutex::default(),
            returned: Arc::default(),
            release: Arc::default(),
        }
    }
}

impl Drop for FakeIo {
    fn drop(&mut self) {
        self.release.store(true, Ordering::SeqCst);
    }
}

impl FakeIo {
    fn sync_dir(&self, halt: &Halt) -> io::Result<()> {
        match &self.dir_sync {
            DirSync::Ok => Ok(()),
            DirSync::Fail => Err(io::Error::from_raw_os_error(5)),
            DirSync::Stop(op) => {
                op.cancel();
                let t0 = Instant::now();
                while t0.elapsed() < STOP_LATENCY {
                    if let Err(e) = halt.check() {
                        self.dir_halted.store(true, Ordering::SeqCst);
                        return Err(e.into());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(())
            }
        }
    }
}

impl RemuxIo for FakeIo {
    fn sync(
        &self,
        file: &std::fs::File,
        halt: &Halt,
        on: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        let m = file.metadata()?;
        if m.is_dir() {
            return self.sync_dir(halt);
        }
        if !m.is_file() || self.sync.pieces == 0 {
            return Ok(());
        }
        self.in_sync.store(true, Ordering::SeqCst);
        let window = match &self.sync.stop {
            Some(op) => {
                *self.sync_stopped.lock().unwrap() = Some(Instant::now());
                op.cancel();
                STOP_LATENCY
            }
            None => WINDOW,
        };
        let (len, p) = (m.len(), Counter::new());
        let mut timer = StallTimer::new(window, &p);
        let piece = len.div_ceil(self.sync.pieces).max(1);
        let mut done = 0;
        for i in 0..self.sync.pieces {
            let start = Instant::now();
            let stalled = self.sync.stall_at.is_some_and(|k| i >= k);
            while stalled || start.elapsed() < self.sync.gap {
                halt.check()?;
                if timer.poll(&p) == Stall::Expired {
                    return Err(libfreemkv::Error::SyncTimeout.into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            done = (done + piece).min(len);
            p.bump();
            on(done, len);
        }
        Ok(())
    }

    fn open_read(&self, path: &Path) -> io::Result<Box<dyn ReadSeek>> {
        Ok(Box::new(Throttled {
            inner: std::fs::File::open(path)?,
            chunk: self.read.chunk.max(1),
            delay: self.read.delay,
            block_after: self.read.block_after,
            returned: self.returned.clone(),
            release: self.release.clone(),
        }))
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn Write + Send>> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        Ok(Box::new(Faulty {
            inner: file,
            block_after: self.write.block_after,
            short: self.write.short,
            zeros: self.write.zeros,
            slow_close: self.write.slow_close,
            delay: self.write.delay,
            written: 0,
            release: self.release.clone(),
        }))
    }

    fn timing(&self) -> RemuxTiming {
        self.timing
    }

    fn remover(&self) -> fn(&Path) -> io::Result<()> {
        self.remover
    }
    fn toucher(&self) -> fn(&std::fs::File) {
        self.toucher
    }
    fn opener(&self) -> fn(&Path) -> io::Result<std::fs::File> {
        self.opener
    }
}

// A copy destination per `WritePlan`.
struct Faulty {
    inner: std::fs::File,
    block_after: Option<u64>,
    short: bool,
    zeros: bool,
    slow_close: Duration,
    delay: Duration,
    written: u64,
    release: Arc<AtomicBool>,
}

impl Drop for Faulty {
    fn drop(&mut self) {
        std::thread::sleep(self.slow_close);
    }
}

impl Write for Faulty {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.block_after.is_some_and(|b| self.written >= b) {
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let n = match self.block_after {
            Some(b) => buf.len().min(
                usize::try_from(b.saturating_sub(self.written))
                    .unwrap()
                    .max(1),
            ),
            None => buf.len(),
        };
        let data = if self.zeros {
            vec![0; n]
        } else {
            buf[..n].to_vec()
        };
        let kept = if self.short { n - 1 } else { n };
        if (self.written + n as u64) >> 20 != self.written >> 20 {
            std::thread::sleep(self.delay);
        }
        self.inner.write_all(&data[..kept])?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// Reads at most `chunk` bytes after `delay`; past `block_after` bytes, blocks until released.
struct Throttled {
    inner: std::fs::File,
    chunk: usize,
    delay: Duration,
    block_after: Option<u64>,
    returned: Arc<AtomicU64>,
    release: Arc<AtomicBool>,
}

impl Read for Throttled {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let so_far = self.returned.load(Ordering::SeqCst);
        if self.block_after.is_some_and(|b| so_far >= b) {
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        std::thread::sleep(self.delay);
        let n = buf.len().min(self.chunk);
        let n = self.inner.read(&mut buf[..n])?;
        self.returned.fetch_add(n as u64, Ordering::SeqCst);
        Ok(n)
    }
}

impl Seek for Throttled {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

// Records `(pass, bytes_done, bytes_total, at)` for every progress call, plus phase order.
#[derive(Default)]
struct Watch {
    progress: Mutex<Vec<(String, u64, u64, Instant)>>,
    phases: Mutex<Vec<String>>,
    verdicts: AtomicUsize,
    cancel: AtomicBool,
}

impl Sink for Watch {
    fn progress(&self, p: &crate::sink::Progress) {
        let at = Instant::now();
        let row = (p.pass.to_string(), p.bytes_done, p.bytes_total, at);
        self.progress.lock().unwrap().push(row);
    }
    fn event(&self, e: &Event<'_>) {
        if let Event::Phase { name } = e {
            self.phases.lock().unwrap().push(name.to_string());
        }
        if matches!(e, Event::Verify { .. }) {
            self.verdicts.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn should_cancel(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl Watch {
    fn of(&self, pass: &str) -> Vec<(u64, u64, Instant)> {
        let rows = self.progress.lock().unwrap();
        rows.iter()
            .filter(|r| r.0 == pass)
            .map(|r| (r.1, r.2, r.3))
            .collect()
    }
}

fn run(
    target: &Path,
    sink: &dyn Sink,
    op: &Halt,
    rio: &dyn RemuxIo,
    mux: impl FnOnce(&str) -> io::Result<libfreemkv::MuxOutcome>,
) -> io::Result<RemuxReport> {
    let halt = EngineHalt::new(op, None).with_sink(sink);
    let j = job(target.to_path_buf(), true);
    land_verified(&j, 0, &title(600.0), sink, &halt, rio, None, mux)
}

fn good() -> Vec<u8> {
    mkv(600.0, Some(598), 1)
}

// "`.partial` removed; target bytes and mtime unchanged; no `.lock` left" (ET14, ET16).
fn untouched(target: &Path, mtime: std::time::SystemTime) {
    assert_eq!(
        std::fs::read(target).unwrap(),
        b"old",
        "target bytes changed"
    );
    assert_eq!(
        std::fs::metadata(target).unwrap().modified().unwrap(),
        mtime
    );
    assert!(!partial_path(target).exists(), ".partial left behind");
    assert!(!sidecar_for(target).exists(), ".lock left behind");
}

fn old_target(dir: &Path) -> (PathBuf, std::time::SystemTime) {
    let target = dir.join("Movie.mkv");
    std::fs::write(&target, b"old").unwrap();
    let mtime = std::fs::metadata(&target).unwrap().modified().unwrap();
    (target, mtime)
}

fn cancel_later(flag: impl FnOnce() + Send + 'static, after: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(after);
        flag();
    });
}

// ET12 `remux_takes_target_lock` — §4.2: "`land_verified` … takes `<target>.lock` … **before**
// creating `.partial`, so two remuxes of one library file cannot interleave."
#[test]
fn remux_takes_target_lock() {
    let dir = tempfile::tempdir().unwrap();
    let target = Arc::new(dir.path().join("Movie.mkv"));
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let second_muxed = Arc::new(AtomicBool::new(false));
    let t1 = target.clone();
    let first = std::thread::spawn(move || {
        run(&t1, &Events::default(), &Halt::new(), &OsRemuxIo, |dest| {
            let path = dest.strip_prefix("mkv://").unwrap().to_string();
            std::fs::write(&path, good())?;
            wait.recv().unwrap(); // holds the lock with `.partial` written
            Ok(outcome(true))
        })
    });
    let t0 = Instant::now();
    while !sidecar_for(&target).exists() && t0.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        sidecar_for(&target).exists(),
        "the first remux holds <target>.lock"
    );
    let (t2, seen) = (target.clone(), second_muxed.clone());
    let second = std::thread::spawn(move || {
        run(&t2, &Events::default(), &Halt::new(), &OsRemuxIo, |dest| {
            seen.store(true, Ordering::SeqCst);
            writes(mkv(600.0, Some(597), 2), true)(dest)
        })
    });
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !second_muxed.load(Ordering::SeqCst),
        "two writers on <target>.partial"
    );
    go.send(()).unwrap();
    first.join().unwrap().expect("the first lands");
    let r = second
        .join()
        .unwrap()
        .expect("the second proceeds after the first");
    assert_eq!(
        r.verified.tracks.len(),
        2,
        "the target is the second's output"
    );
    assert!(!sidecar_for(&target).exists(), "<target>.lock is gone");
}

// ET12, the other arm — T10 (§3.1): "`TimedOut{artifact_lock}` (E9073)" after the window with
// no progress from a frozen holder.
#[test]
fn remux_lock_wait_times_out_on_a_frozen_holder() {
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let _held = Cleanup {
        partials: Vec::new(),
        locks: vec![ArtifactLock::acquire(&target, &[], &Halt::new()).unwrap()],
        remove: OsRemuxIo.remover(),
        wait: Duration::from_secs(5),
        busy: None,
    };
    let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    let muxed = AtomicBool::new(false);
    let e = run(&target, &Events::default(), &Halt::new(), &rio, |_| {
        muxed.store(true, Ordering::SeqCst);
        Ok(outcome(true))
    })
    .unwrap_err();
    assert_eq!(crate::error_code(&e), Some(libfreemkv::error::E_TIMED_OUT));
    assert!(!muxed.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert_eq!(
        std::fs::metadata(&target).unwrap().modified().unwrap(),
        mtime
    );
    assert!(!partial_path(&target).exists());
}

// ET13 `remux_durable_sync_is_stall_based_and_stoppable` — T12b: "E9056 only on a true 60 s
// stall; Stop → `Halted`"; §5.0: "(a) progresses" at 0.2 × window for over 3 windows.
#[test]
fn remux_durable_sync_is_stall_based_and_stoppable() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let slow = SyncPlan {
        pieces: 16,
        gap: WINDOW / 5,
        stall_at: None,
        stop: None,
    };
    let rio = FakeIo::new(slow, ReadPlan::default());
    let t0 = Instant::now();
    run(
        &target,
        &Events::default(),
        &Halt::new(),
        &rio,
        writes(good(), true),
    )
    .expect("a slow but progressing sync lands");
    assert!(t0.elapsed() > WINDOW * 2, "the sync ran past two windows");

    let (target, mtime) = old_target(dir.path());
    let stall = SyncPlan {
        pieces: 4,
        gap: Duration::ZERO,
        stall_at: Some(1),
        stop: None,
    };
    let rio = FakeIo::new(stall, ReadPlan::default());
    let t0 = Instant::now();
    let e = run(
        &target,
        &Events::default(),
        &Halt::new(),
        &rio,
        writes(good(), true),
    );
    let e = e.unwrap_err();
    assert_eq!(
        crate::error_code(&e),
        Some(libfreemkv::error::E_SYNC_TIMEOUT)
    );
    assert!(t0.elapsed() < WINDOW + STALL_SLACK);
    untouched(&target, mtime);

    let op = Halt::new();
    let stall = SyncPlan {
        pieces: 4,
        gap: Duration::from_secs(30),
        stall_at: None,
        stop: Some(op.clone()),
    };
    let rio = FakeIo::new(stall, ReadPlan::default());
    let e = run(&target, &Events::default(), &op, &rio, writes(good(), true)).unwrap_err();
    let landed = Instant::now();
    assert!(libfreemkv::is_halt(&e), "{e}");
    let stopped_at = rio.sync_stopped.lock().unwrap();
    let stopped_at = stopped_at.expect("stopped inside the sync");
    assert!(landed.saturating_duration_since(stopped_at) < STOP_LATENCY);
    untouched(&target, mtime);
}

// ET14 `remux_cancel_via_op_token_keeps_guarantees` — §4.2: "Cancel guarantees kept exactly,
// whether the cancel comes from `should_cancel` or the op token".
#[test]
fn remux_cancel_via_op_token_keeps_guarantees() {
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let op = Halt::new();
    let e = run(&target, &Events::default(), &op, &OsRemuxIo, |dest| {
        writes(good(), true)(dest)?;
        op.cancel(); // mid-mux: the mux stops incomplete
        Ok(outcome(false))
    })
    .unwrap_err();
    assert!(libfreemkv::is_halt(&e), "{e}");
    untouched(&target, mtime);
}

// ET14 on the real path: the op token reaches the mux itself (no Sink cancel at all).
#[test]
fn remux_iso_with_op_token_stops_the_real_mux() {
    use crate::test_fixtures::{Answer, Calls, K1, K2, bd_image, factory};
    struct CancelAtMux(Halt);
    impl Sink for CancelAtMux {
        fn event(&self, e: &Event<'_>) {
            if matches!(e, Event::Phase { name: "mux" }) {
                self.0.cancel();
            }
        }
    }
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let j = RemuxJob {
        iso: ImageSource::Iso(fx.write(dir.path(), "d.iso")),
        title: Some(1),
        streams: StreamChoice::default(),
        target: target.clone(),
        replace: true,
        default_audio_language: None,
    };
    let op = Halt::new();
    let f = factory(&[(Answer::Online, &[K1, K2])], &Calls::default());
    let e = remux_iso_sources(&j, f, &CancelAtMux(op.clone()), &op).unwrap_err();
    assert!(libfreemkv::is_halt(&e), "{e}");
    untouched(&target, mtime);
}

// ET16 `remux_should_cancel_still_cancels_everywhere` — §4.4: `Sink::should_cancel` is
// "observed during the mux **and** during the durable sync, the lock wait and verify".
// The legacy `remux_iso` (no `Halt`) runs exactly this: a never-cancelled op token.
#[test]
fn remux_should_cancel_still_cancels_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    // Flips the cancel 100 ms on and returns when it did.
    let flip = |w: &Arc<Watch>| {
        let (w, at) = (w.clone(), Arc::new(Mutex::new(None)));
        let at2 = at.clone();
        cancel_later(
            move || {
                *at2.lock().unwrap() = Some(Instant::now());
                w.cancel.store(true, Ordering::SeqCst);
            },
            Duration::from_millis(100),
        );
        at
    };
    // The run ended within the Stop latency of the cancel.
    let lands = |at: &Arc<Mutex<Option<Instant>>>, what: &str| {
        let landed = Instant::now();
        let at = at.lock().unwrap().expect("the cancel was flipped");
        assert!(
            landed.saturating_duration_since(at) < STOP_LATENCY,
            "{what}"
        );
    };
    // (a) mid-mux.
    let (target, mtime) = old_target(dir.path());
    let w = Arc::new(Watch::default());
    let e = run(&target, &*w, &Halt::new(), &OsRemuxIo, |dest| {
        writes(good(), true)(dest)?;
        w.cancel.store(true, Ordering::SeqCst);
        Ok(outcome(false))
    });
    assert!(libfreemkv::is_halt(&e.unwrap_err()), "(a)");
    untouched(&target, mtime);
    // (b) during the durable sync, blocked for 3 × window.
    let w = Arc::new(Watch::default());
    let blocked = SyncPlan {
        pieces: 2,
        gap: WINDOW * 3,
        stall_at: None,
        stop: None,
    };
    let rio = FakeIo::new(blocked, ReadPlan::default());
    let at = flip(&w);
    let e = run(&target, &*w, &Halt::new(), &rio, writes(good(), true)).unwrap_err();
    lands(&at, "(b) the Stop waited out the sync");
    assert!(
        libfreemkv::is_halt(&e) && rio.in_sync.load(Ordering::SeqCst),
        "(b) {e}"
    );
    untouched(&target, mtime);
    // (c) while waiting for the sidecar lock: no `.partial` is ever created.
    let held = Cleanup {
        partials: Vec::new(),
        locks: vec![ArtifactLock::acquire(&target, &[], &Halt::new()).unwrap()],
        remove: OsRemuxIo.remover(),
        wait: Duration::from_secs(5),
        busy: None,
    };
    let w = Arc::new(Watch::default());
    let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    let _ = flip(&w);
    let muxed = AtomicBool::new(false);
    let e = run(&target, &*w, &Halt::new(), &rio, |_| {
        muxed.store(true, Ordering::SeqCst);
        Ok(outcome(true))
    })
    .unwrap_err();
    assert!(libfreemkv::is_halt(&e), "(c) {e}");
    assert!(!muxed.load(Ordering::SeqCst), "(c) nothing muxed");
    drop(held);
    untouched(&target, mtime);
    // (d) during verify, the reader blocked.
    let w = Arc::new(Watch::default());
    let blocking = ReadPlan {
        chunk: 16,
        delay: Duration::ZERO,
        block_after: Some(16),
    };
    let mut rio = FakeIo::new(SyncPlan::default(), blocking);
    rio.timing.verify_stall = Duration::from_secs(30);
    let at = flip(&w);
    let e = run(&target, &*w, &Halt::new(), &rio, writes(good(), true)).unwrap_err();
    lands(&at, "(d) the Stop waited out the verify");
    assert!(libfreemkv::is_halt(&e), "(d) {e}");
    assert_eq!(w.verdicts.load(Ordering::SeqCst), 0, "(d) no verdict");
    untouched(&target, mtime);
}

// ET17 `remux_preempt_then_requeue_same_target` — §4.2: "The lock is released before
// `remux_iso` returns, so a canceller that immediately re-queues the same target … can
// acquire it at once."
#[test]
fn remux_preempt_then_requeue_same_target() {
    use crate::test_fixtures::{Answer, Calls, K1, K2, bd_image, factory};
    struct CancelAtMux(AtomicBool);
    impl Sink for CancelAtMux {
        fn event(&self, e: &Event<'_>) {
            if matches!(e, Event::Phase { name: "mux" }) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        fn should_cancel(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let j = RemuxJob {
        iso: ImageSource::Iso(fx.write(dir.path(), "d.iso")),
        title: Some(1),
        streams: StreamChoice::default(),
        target: target.clone(),
        replace: true,
        default_audio_language: None,
    };
    let f = || factory(&[(Answer::Online, &[K1, K2])], &Calls::default());
    let never = Halt::new();
    let e = remux_iso_sources(&j, f(), &CancelAtMux(AtomicBool::new(false)), &never);
    assert!(libfreemkv::is_halt(&e.unwrap_err()));
    untouched(&target, mtime);
    let t0 = Instant::now();
    let r = remux_iso_sources(&j, f(), &crate::NoopSink, &never).expect("the re-queue lands");
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "the lock was free at once"
    );
    assert!(r.replaced);
    assert_eq!(
        verify_mkv(&target, &fx.disc.titles[1])
            .unwrap()
            .tracks
            .len(),
        r.verified.tracks.len()
    );
    assert!(!sidecar_for(&target).exists());
}

// ET19 `remux_sync_emits_activity_while_healthy` — §4.4: `"sync"` progress "on **every**
// increase of `bytes_done`, rate-limited"; "`Event::Phase { name: "sync" }` (**new name**)".
#[test]
fn remux_sync_emits_activity_while_healthy() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let healthy = SyncPlan {
        pieces: 40,
        gap: Duration::from_millis(20),
        stall_at: None,
        stop: None,
    };
    let rio = FakeIo::new(healthy, ReadPlan::default());
    let w = Watch::default();
    run(&target, &w, &Halt::new(), &rio, writes(good(), true)).unwrap();
    let phases = w.phases.lock().unwrap().clone();
    assert_eq!(phases, ["mux", "sync", "verify", "replace"]);
    let sync = w.of("sync");
    assert!(sync.len() >= 10, "{} sync calls", sync.len());
    // Pieces land >= 20 ms apart and the rate limit is 10 ms: every piece is reported, so no
    // step skips one (bytes, not wall clock: scheduler stalls delay both sides alike).
    let piece = (good().len() as u64).div_ceil(40);
    assert!(sync[0].0 <= piece, "a silent first piece");
    assert!(
        sync.windows(2).all(|p| p[1].0 - p[0].0 <= piece),
        "a silent gap"
    );
    assert!(
        sync.windows(2).all(|p| p[0].0 < p[1].0),
        "bytes_done is monotonic"
    );
    let (done, total, _) = *sync.last().unwrap();
    assert_eq!(done, total, "the phase ends at the file length");
}

// ET20 `remux_sync_stall_goes_silent_then_fails` — §4.4: "no call while no bytes become
// durable. A truly stalled flush is silent … T12b fails with E9056 after 60 s".
#[test]
fn remux_sync_stall_goes_silent_then_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let stall = SyncPlan {
        pieces: 20,
        gap: Duration::from_millis(10),
        stall_at: Some(5),
        stop: None,
    };
    let rio = FakeIo::new(stall, ReadPlan::default());
    let w = Watch::default();
    let e = run(&target, &w, &Halt::new(), &rio, writes(good(), true)).unwrap_err();
    assert_eq!(
        crate::error_code(&e),
        Some(libfreemkv::error::E_SYNC_TIMEOUT)
    );
    let sync = w.of("sync");
    let (done, total, _) = *sync.last().unwrap();
    assert!(
        done < total && sync.len() <= 5,
        "sync progress after the stall point"
    );
    untouched(&target, mtime);
}

// ET21 `remux_verify_emits_activity_while_healthy` — §4.5: "a counting reader that adds
// each successful read's byte count … Seeks do not count."
#[test]
fn remux_verify_emits_activity_while_healthy() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let slow = ReadPlan {
        chunk: 8,
        delay: Duration::from_millis(15),
        block_after: None,
    };
    let rio = FakeIo::new(SyncPlan::default(), slow);
    let w = Watch::default();
    run(&target, &w, &Halt::new(), &rio, writes(good(), true)).unwrap();
    let verify = w.of("verify");
    assert!(verify.len() >= 5, "{} verify calls", verify.len());
    // Polled reports carry scheduler jitter: the gap bound is a few windows (a silent verify
    // shows none for its whole run), so a loaded runner's stall does not fail it.
    assert!(
        verify
            .windows(2)
            .all(|p| p[0].0 < p[1].0 && p[1].2 - p[0].2 < WINDOW * 4)
    );
    let (done, total, _) = *verify.last().unwrap();
    assert_eq!(total, std::fs::metadata(&target).unwrap().len());
    assert!(
        done <= rio.returned.load(Ordering::SeqCst),
        "seeks add nothing"
    );
}

// ET22 `remux_verify_stall_goes_silent_then_fails` — T30: "60 s with no bytes read →
// `TimedOut { op: "verify" }` (E9073); `.partial` removed; target untouched; cancel → `Halted`".
#[test]
fn remux_verify_stall_goes_silent_then_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let blocks = ReadPlan {
        chunk: 16,
        delay: Duration::ZERO,
        block_after: Some(32),
    };
    let rio = FakeIo::new(SyncPlan::default(), blocks);
    let w = Watch::default();
    let t0 = Instant::now();
    let e = run(&target, &w, &Halt::new(), &rio, writes(good(), true)).unwrap_err();
    assert_eq!(crate::error_code(&e), Some(libfreemkv::error::E_TIMED_OUT));
    assert!(t0.elapsed() < WINDOW + STALL_SLACK);
    assert!(
        w.of("verify").iter().all(|v| v.0 <= 32),
        "verify progress after the block"
    );
    untouched(&target, mtime);
}

// §4.2: "ST-E1 adds … `mux_image_titles_with(.., &Halt)`; the old functions call them with a
// never-cancelled private `Halt`".
#[test]
fn mux_image_titles_with_honours_the_op_token() {
    use crate::test_fixtures::{Answer, Calls, K1, K2, bd_image, factory};
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let src = ImageSource::Iso(fx.write(dir.path(), "d.iso"));
    let f = factory(&[(Answer::Online, &[K1, K2])], &Calls::default());
    let opened = open_image_with(&src, OpenImageOptions::resolve(f)).unwrap();
    let dest = |i: usize| format!("mkv://{}", dir.path().join(format!("t{i}.mkv")).display());
    let op = Halt::new();
    op.cancel();
    let plan = MuxPlan::new(vec![1]);
    let out = mux_image_titles_with(&opened, &plan, &dest, &crate::NoopSink, &op);
    assert_eq!(out, RipOutcome::Halted);
    assert!(!dir.path().join("t1.mkv").exists());
    let out = mux_image_titles(&opened, &plan, &dest, &crate::NoopSink);
    assert_eq!(out, RipOutcome::Ok { titles_written: 1 });
}

// §4.5 on the real path: remux's explicit sync "calls `durable_sync_file` directly with a
// closure onto the same Sink" — the production primitive reports the `.partial` durable.
#[test]
fn remux_real_sync_reports_through_the_sink() {
    use crate::test_fixtures::{Answer, Calls, K1, K2, bd_image, factory};
    let fx = bd_image(&[Some(K1), Some(K2)], 2);
    let dir = tempfile::tempdir().unwrap();
    let j = RemuxJob {
        iso: ImageSource::Iso(fx.write(dir.path(), "d.iso")),
        title: Some(1),
        streams: StreamChoice::default(),
        target: dir.path().join("Movie.mkv"),
        replace: false,
        default_audio_language: None,
    };
    let w = Watch::default();
    let f = factory(&[(Answer::Online, &[K1, K2])], &Calls::default());
    remux_iso_sources(&j, f, &w, &Halt::new()).unwrap();
    assert_eq!(
        *w.phases.lock().unwrap(),
        ["open", "mux", "sync", "verify", "replace"]
    );
    let (done, total, _) = *w.of("sync").last().expect("sync activity");
    assert_eq!(
        (done, total),
        (total, std::fs::metadata(&j.target).unwrap().len())
    );
    let (done, total, _) = *w.of("verify").last().expect("verify activity");
    assert!(done > 0 && done <= total);
}

// ET11 `artifact_lock_survives_real_mapfile_flush` — §2.5: "A lock on the mapfile would pin
// the old inode after the first flush and exclude nothing"; SS-11 rename(): "a link named
// new shall remain visible to other threads throughout the renaming operation".
#[test]
fn artifact_lock_survives_real_mapfile_flush() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("Movie.iso");
    let mf = crate::mapfile_path_for(&iso);
    let mut map = crate::Mapfile::create(&mf, 1 << 20, "t").unwrap();
    let held = ArtifactLock::acquire(&iso, &[&mf], &Halt::new()).unwrap();
    let got = Arc::new(Mutex::new(None));
    let (iso2, mf2, got2) = (iso.clone(), mf.clone(), got.clone());
    let waiter = std::thread::spawn(move || {
        let r = ArtifactLock::acquire(&iso2, &[&mf2], &Halt::new());
        *got2.lock().unwrap() = Some(Instant::now());
        r
    });
    for i in 0..10u64 {
        map.record(i * 2048, 2048, crate::SectorStatus::Finished)
            .unwrap();
        map.flush().unwrap(); // the real tmp + rename
        std::thread::sleep(Duration::from_millis(50));
        assert!(got.lock().unwrap().is_none(), "acquired while held");
    }
    let released = Instant::now();
    drop(held);
    let lock = waiter.join().unwrap().expect("acquires once released");
    assert!(got.lock().unwrap().unwrap() >= released);
    assert_eq!(lock.path(), sidecar_for(&iso));
}

// §2.6: "**Done after Stop** only if the commit … happened before `t_cancel`" — the rename is
// the commit, so a Stop that lands before it is Halted with the target untouched.
#[test]
fn a_stop_before_the_rename_leaves_the_target() {
    struct CancelAtReplace(AtomicBool);
    impl Sink for CancelAtReplace {
        fn event(&self, e: &Event<'_>) {
            if matches!(e, Event::Phase { name: "replace" }) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        fn should_cancel(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let sink = CancelAtReplace(AtomicBool::new(false));
    let e = run(
        &target,
        &sink,
        &Halt::new(),
        &OsRemuxIo,
        writes(good(), true),
    )
    .unwrap_err();
    assert!(libfreemkv::is_halt(&e), "{e}");
    untouched(&target, mtime);
}

// §2.6 and §4.4: a Stop during the folder sync lands after the rename committed, so it cuts
// only the sync short and the remux is Done.
#[cfg(unix)]
#[test]
fn a_stop_after_the_rename_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let (target, _) = old_target(dir.path());
    let op = Halt::new();
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.dir_sync = DirSync::Stop(op.clone());
    let sink = Events::default();
    let r = run(&target, &sink, &op, &rio, writes(good(), true))
        .expect("the target was replaced before the Stop: Done");
    assert!(
        rio.dir_halted.load(Ordering::SeqCst),
        "the Stop reached the folder sync"
    );
    assert!(r.replaced);
    assert!(sink.0.lock().unwrap().contains(&"replaced".to_string()));
    assert_eq!(std::fs::read(&target).unwrap(), good());
    assert!(!partial_path(&target).exists() && !sidecar_for(&target).exists());
}

// Once the rename committed, a failed folder sync cannot undo it: the caller is told the
// target was replaced (Done, with `Event::Replaced`), not that the remux failed.
#[cfg(unix)]
#[test]
fn a_failed_folder_sync_after_the_rename_still_reports_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (target, _) = old_target(dir.path());
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.dir_sync = DirSync::Fail;
    let sink = Events::default();
    let r = run(&target, &sink, &Halt::new(), &rio, writes(good(), true))
        .expect("the rename committed: Done");
    assert!(r.replaced);
    assert!(sink.0.lock().unwrap().contains(&"replaced".to_string()));
    assert_eq!(std::fs::read(&target).unwrap(), good());
    assert!(!partial_path(&target).exists() && !sidecar_for(&target).exists());
}

// T10 (§2.5, §3.1): a waiter on `<target>.lock` reads the holder's progress as the size or
// mtime of `<target>.partial`, so a slow but healthy sync and verify must keep changing it.
#[test]
fn remux_holder_stays_observable_during_sync_and_verify() {
    struct Stamps {
        partial: PathBuf,
        at: Mutex<Vec<(String, std::time::SystemTime)>>,
    }
    impl Sink for Stamps {
        fn event(&self, e: &Event<'_>) {
            if let Event::Phase { name } = e {
                let m = std::fs::metadata(&self.partial).and_then(|m| m.modified());
                if let Ok(m) = m {
                    self.at.lock().unwrap().push((name.to_string(), m));
                }
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let slow_sync = SyncPlan {
        pieces: 10,
        gap: Duration::from_millis(20),
        stall_at: None,
        stop: None,
    };
    let slow_read = ReadPlan {
        chunk: 8,
        delay: Duration::from_millis(5),
        block_after: None,
    };
    let rio = FakeIo::new(slow_sync, slow_read);
    let sink = Stamps {
        partial: partial_path(&target),
        at: Mutex::default(),
    };
    run(&target, &sink, &Halt::new(), &rio, writes(good(), true)).unwrap();
    let at = sink.at.lock().unwrap().clone();
    let names: Vec<&str> = at.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["sync", "verify", "replace"]);
    assert_ne!(
        at[0].1, at[1].1,
        "no holder progress visible during the sync"
    );
    assert_ne!(at[1].1, at[2].1, "no holder progress visible during verify");
}

// `run` for the staged path: mux into `stage`, copy beside the target, then replace.
fn run_staged(
    target: &Path,
    stage: &Path,
    sink: &dyn Sink,
    op: &Halt,
    rio: &dyn RemuxIo,
    mux: impl FnOnce(&str) -> io::Result<libfreemkv::MuxOutcome>,
) -> io::Result<RemuxReport> {
    let halt = EngineHalt::new(op, None).with_sink(sink);
    let j = job(target.to_path_buf(), true);
    land_verified(&j, 0, &title(600.0), sink, &halt, rio, Some(stage), mux)
}

// The staged copy to the library share is a wait like every other (§3.1 HR1, §4.2): a Stop
// ends a copy blocked in a write within the Stop latency, a copy with no bytes written for
// the window fails E9073, and the target is untouched either way.
#[test]
fn remux_staged_copy_is_stall_based_and_stoppable() {
    // Stops 50 ms into the copy phase, holding the stage open to see its blocks freed.
    struct StopInCopy {
        stage: PathBuf,
        copy_at: Mutex<Option<Instant>>,
        // When the cancel was first reported.
        stopped_at: Mutex<Option<Instant>>,
        held: Mutex<Option<std::fs::File>>,
    }
    impl Sink for StopInCopy {
        fn event(&self, e: &Event<'_>) {
            if matches!(e, Event::Phase { name: "copy" }) {
                *self.held.lock().unwrap() = std::fs::File::open(&self.stage).ok();
                *self.copy_at.lock().unwrap() = Some(Instant::now());
            }
        }
        fn should_cancel(&self) -> bool {
            let at = *self.copy_at.lock().unwrap();
            let stop = at.is_some_and(|t| t.elapsed() >= Duration::from_millis(50));
            if stop {
                self.stopped_at
                    .lock()
                    .unwrap()
                    .get_or_insert_with(Instant::now);
            }
            stop
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.block_after = Some(16);
    // Unblocks the write long after the Stop, so a copy that ignores Stop still ends.
    let release = rio.release.clone();
    cancel_later(
        move || release.store(true, Ordering::SeqCst),
        STOP_LATENCY * 5,
    );
    let sink = StopInCopy {
        stage: stage.clone(),
        copy_at: Mutex::default(),
        stopped_at: Mutex::default(),
        held: Mutex::default(),
    };
    let e = run_staged(
        &target,
        &stage,
        &sink,
        &Halt::new(),
        &rio,
        writes(good(), true),
    );
    let landed = Instant::now();
    let stopped_at = sink.stopped_at.lock().unwrap().expect("the Stop was seen");
    let held = sink.held.lock().unwrap().take().expect("the stage existed");
    assert_eq!(
        held.metadata().unwrap().len(),
        0,
        "a leaked copy pins the stage"
    );
    let e = e.unwrap_err();
    assert!(libfreemkv::is_halt(&e), "{e}");
    assert!(
        landed.saturating_duration_since(stopped_at) < STOP_LATENCY,
        "the Stop waited out the blocked write"
    );
    untouched(&target, mtime);
    assert!(!stage.exists());

    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.block_after = Some(16);
    let never = Halt::new();
    let t0 = Instant::now();
    let e = run_staged(
        &target,
        &stage,
        &Events::default(),
        &never,
        &rio,
        writes(good(), true),
    );
    let e = e.unwrap_err();
    let stalled = libfreemkv::Error::TimedOut { op: "copy" };
    assert_eq!(e.to_string(), stalled.to_string());
    assert!(t0.elapsed() < WINDOW + STALL_SLACK);
    untouched(&target, mtime);
    assert!(!stage.exists());
}

// A staged copy that lands short fails after its sync, before verify, and the old target stays.
#[test]
fn remux_staged_copy_size_mismatch_keeps_old_target() {
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.short = true;
    let sink = Events::default();
    let e = run_staged(
        &target,
        &stage,
        &sink,
        &Halt::new(),
        &rio,
        writes(good(), true),
    );
    let e = e.unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
    let events = sink.0.lock().unwrap().clone();
    assert_eq!(
        events.last().map(String::as_str),
        Some("phase:sync"),
        "{events:?}"
    );
    untouched(&target, mtime);
    assert!(!stage.exists());
}

// The library copy is verified itself: a copy that fails verify never replaces the target.
#[test]
fn remux_staged_copy_that_fails_verify_keeps_old_target() {
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.zeros = true;
    let sink = Events::default();
    let e = run_staged(
        &target,
        &stage,
        &sink,
        &Halt::new(),
        &rio,
        writes(good(), true),
    );
    let e = e.unwrap_err();
    assert!(!libfreemkv::is_halt(&e), "{e}");
    let events = sink.0.lock().unwrap().clone();
    let tail: Vec<&str> = events
        .iter()
        .rev()
        .take(3)
        .rev()
        .map(String::as_str)
        .collect();
    assert_eq!(
        tail,
        ["phase:sync", "phase:verify", "verify:false"],
        "{events:?}"
    );
    untouched(&target, mtime);
    assert!(!stage.exists());
}

#[cfg(unix)]
#[derive(Default)]
struct Logs(Mutex<Vec<String>>);
#[cfg(unix)]
impl Sink for Logs {
    fn log(&self, _level: Level, msg: &str) {
        self.0.lock().unwrap().push(msg.to_string());
    }
}

// The folder-sync warning names a Stop only when it was one.
#[cfg(unix)]
#[test]
fn the_folder_sync_warning_names_a_stop_only_when_it_was_one() {
    let dir = tempfile::tempdir().unwrap();
    let (target, _) = old_target(dir.path());
    let op = Halt::new();
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.dir_sync = DirSync::Stop(op.clone());
    let logs = Logs::default();
    run(&target, &logs, &op, &rio, writes(good(), true)).unwrap();
    let said = logs.0.lock().unwrap().join("\n");
    assert!(said.contains("stopped during the folder sync"), "{said}");

    let dir = tempfile::tempdir().unwrap();
    let (target, _) = old_target(dir.path());
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.dir_sync = DirSync::Fail;
    let logs = Logs::default();
    run(&target, &logs, &Halt::new(), &rio, writes(good(), true)).unwrap();
    let said = logs.0.lock().unwrap().join("\n");
    assert!(said.contains("folder sync failed"), "{said}");
    assert!(!said.contains("stopped during"), "{said}");
}

// A share may flush for minutes when the copy is closed. No byte counter moves then, so the
// copy must not wait on the close to report.
#[test]
fn a_slow_close_of_the_staged_copy_is_not_a_stall() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.slow_close = WINDOW * 2;
    run_staged(
        &target,
        &stage,
        &Events::default(),
        &Halt::new(),
        &rio,
        writes(good(), true),
    )
    .expect("a slow close is no stall");
    assert_eq!(std::fs::read(&target).unwrap(), good());
}

// A Stop returns although removing the partial files hangs, as on a dead share.
#[test]
fn a_stop_returns_although_the_cleanup_hangs() {
    // Stops once the copy phase starts, noting when it first said so.
    #[derive(Default)]
    struct StopInCopy {
        copying: AtomicBool,
        stopped_at: Mutex<Option<Instant>>,
    }
    impl Sink for StopInCopy {
        fn event(&self, e: &Event<'_>) {
            if matches!(e, Event::Phase { name: "copy" }) {
                self.copying.store(true, Ordering::SeqCst);
            }
        }
        fn should_cancel(&self) -> bool {
            let stop = self.copying.load(Ordering::SeqCst);
            if stop {
                let mut at = self.stopped_at.lock().unwrap();
                at.get_or_insert_with(Instant::now);
            }
            stop
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let (target, _) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.block_after = Some(16);
    rio.timing.cleanup_wait = Duration::from_millis(200);
    rio.remover = |path| {
        std::thread::sleep(Duration::from_secs(5));
        std::fs::remove_file(path)
    };
    let release = rio.release.clone();
    cancel_later(
        move || release.store(true, Ordering::SeqCst),
        STOP_LATENCY * 5,
    );
    let sink = StopInCopy::default();
    let e = run_staged(
        &target,
        &stage,
        &sink,
        &Halt::new(),
        &rio,
        writes(good(), true),
    )
    .unwrap_err();
    let landed = Instant::now();
    assert!(libfreemkv::is_halt(&e), "{e}");
    let stopped_at = sink.stopped_at.lock().unwrap().expect("the Stop was seen");
    let waited = landed.saturating_duration_since(stopped_at);
    assert!(
        waited < STOP_LATENCY + Duration::from_millis(500),
        "{waited:?}"
    );
}

// A staged remux writes elsewhere until its copy: a waiter on `<target>.lock` must still see
// `<target>.partial` move.
#[test]
fn a_staged_remux_shows_its_progress_beside_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let stage = dir.path().join("7.mkv.partial");
    let beside = partial_path(&target);
    let mut seen = Vec::new();
    let mux = |dest: &str| -> io::Result<libfreemkv::MuxOutcome> {
        let path = dest.strip_prefix("mkv://").unwrap();
        let bytes = good();
        for step in 1..=5 {
            std::fs::write(path, &bytes[..bytes.len() * step / 5])?;
            std::thread::sleep(Duration::from_millis(50));
            seen.push(std::fs::metadata(&beside).and_then(|m| m.modified()).ok());
        }
        Ok(outcome(true))
    };
    let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    run_staged(&target, &stage, &Events::default(), &Halt::new(), &rio, mux).expect("lands");
    assert!(seen.iter().all(Option::is_some), "{seen:?}");
    assert!(seen.windows(2).any(|w| w[0] != w[1]), "{seen:?}");
    assert!(!beside.exists());
}

// A partial file left on the share by a killed run does not fail the next staged remux.
#[test]
fn a_staged_remux_replaces_a_leftover_partial() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let stage = dir.path().join("7.mkv.partial");
    std::fs::write(partial_path(&target), b"junk").unwrap();
    let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    let mux = writes(good(), true);
    run_staged(&target, &stage, &Events::default(), &Halt::new(), &rio, mux).expect("lands");
    assert_eq!(std::fs::read(&target).unwrap(), good());
}

// The copy to the share reports how fast it goes and how long is left.
#[test]
fn a_staged_copy_reports_speed_and_time_left() {
    #[derive(Default)]
    struct Copying(AtomicBool);
    impl Sink for Copying {
        fn progress(&self, p: &crate::sink::Progress) {
            if p.pass == "copy" && p.speed_bps > 0 && p.eta_secs.is_some() {
                self.0.store(true, Ordering::SeqCst);
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.delay = Duration::from_millis(20);
    rio.timing.activity_every = Duration::from_millis(10);
    let mut bytes = good();
    bytes.resize(16 << 20, 0);
    let sink = Copying::default();
    // The padding makes the copy long enough to tick; the probe ignores bytes after the segment.
    let mux = writes(bytes, true);
    let _ = run_staged(&target, &stage, &sink, &Halt::new(), &rio, mux);
    assert!(sink.0.load(Ordering::SeqCst));
}

// Sync and verify report a speed, and sync a time left: a front end reads 0 as a stall.
// Verify reads only the header and the index, so it has no time left.
#[test]
fn remux_sync_and_verify_report_their_speed() {
    #[derive(Default)]
    struct Rates(Mutex<Vec<crate::sink::Progress>>);
    impl Sink for Rates {
        fn progress(&self, p: &crate::sink::Progress) {
            self.0.lock().unwrap().push(p.clone());
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let healthy = SyncPlan {
        pieces: 40,
        gap: Duration::from_millis(20),
        stall_at: None,
        stop: None,
    };
    let slow = ReadPlan {
        chunk: 8,
        delay: Duration::from_millis(15),
        block_after: None,
    };
    let rio = FakeIo::new(healthy, slow);
    let rates = Rates::default();
    // Bytes past the segment are ignored by verify; they make the sync's rate measurable.
    let mut bytes = good();
    bytes.resize(64 << 10, 0);
    run(&target, &rates, &Halt::new(), &rio, writes(bytes, true)).unwrap();
    let ticks = rates.0.lock().unwrap();
    assert!(
        ticks
            .iter()
            .any(|p| p.pass == "sync" && p.speed_bps > 0 && p.eta_secs.is_some()),
        "{ticks:?}"
    );
    assert!(
        ticks.iter().any(|p| p.pass == "verify" && p.speed_bps > 0),
        "{ticks:?}"
    );
    assert!(
        ticks
            .iter()
            .all(|p| p.pass != "verify" || p.eta_secs.is_none()),
        "{ticks:?}"
    );
}

// A share that holds the mtime bump (it writes back first) holds neither a Stop nor the stall
// timer, in the sync and in the verify.
#[test]
fn a_stop_is_seen_while_a_lock_beat_hangs() {
    for pass in ["sync", "verify"] {
        let dir = tempfile::tempdir().unwrap();
        let (target, mtime) = old_target(dir.path());
        let slow_sync = SyncPlan {
            pieces: if pass == "sync" { 200 } else { 0 },
            gap: Duration::from_millis(10),
            ..SyncPlan::default()
        };
        let slow_read = ReadPlan {
            chunk: 8,
            delay: Duration::from_millis(20),
            block_after: None,
        };
        let mut rio = FakeIo::new(slow_sync, slow_read);
        rio.toucher = |_| std::thread::sleep(Duration::from_secs(3));
        let op = Halt::new();
        let stop = op.clone();
        let after = Duration::from_millis(100);
        let t0 = Instant::now();
        cancel_later(move || stop.cancel(), after);
        let sink = Watch::default();
        let e = run(&target, &sink, &op, &rio, writes(good(), true)).unwrap_err();
        let took = t0.elapsed();
        assert!(libfreemkv::is_halt(&e), "{pass}: {e}");
        assert!(took < after + STOP_LATENCY, "{pass}: took {took:?}");
        untouched(&target, mtime);
    }
}

// Two remuxes given one stage take turns on it: the second waits for the first, and each
// lands its own bytes.
#[test]
fn two_remuxes_never_share_one_stage() {
    let dir = tempfile::tempdir().unwrap();
    for sub in ["a", "b", "ssd"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
    }
    let a = dir.path().join("a/Movie.mkv");
    let b = dir.path().join("b/Movie.mkv");
    let stage = dir.path().join("ssd/1.mkv.partial");
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let (t1, s1) = (a.clone(), stage.clone());
    let first = std::thread::spawn(move || {
        let (sink, op) = (Events::default(), Halt::new());
        run_staged(&t1, &s1, &sink, &op, &OsRemuxIo, |dest| {
            let path = dest.strip_prefix("mkv://").unwrap().to_string();
            std::fs::write(&path, good())?;
            wait.recv().unwrap(); // holds the stage with its output written
            Ok(outcome(true))
        })
    });
    let t0 = Instant::now();
    while !stage.exists() && t0.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(stage.exists(), "the first remux wrote its stage");
    let second_muxed = Arc::new(AtomicBool::new(false));
    let (t2, s2, seen) = (b.clone(), stage.clone(), second_muxed.clone());
    let second = std::thread::spawn(move || {
        let (sink, op) = (Events::default(), Halt::new());
        run_staged(&t2, &s2, &sink, &op, &OsRemuxIo, |dest| {
            seen.store(true, Ordering::SeqCst);
            writes(mkv(600.0, Some(597), 2), true)(dest)
        })
    });
    std::thread::sleep(Duration::from_millis(300));
    let early = second_muxed.load(Ordering::SeqCst);
    go.send(()).unwrap();
    let (first, second) = (first.join().unwrap(), second.join().unwrap());
    assert!(!early, "two writers on one stage");
    first.expect("the first lands");
    second.expect("the second proceeds after the first");
    assert_eq!(std::fs::read(&a).unwrap(), good());
    assert_eq!(std::fs::read(&b).unwrap(), mkv(600.0, Some(597), 2));
    assert!(!sidecar_for(&stage).exists(), "the stage's lock is gone");
}

// A remux waiting on a stage watches the stage, which its holder must keep changing while it
// copies to the share.
#[test]
fn a_stage_stays_observable_during_the_copy() {
    struct Stamps {
        stage: PathBuf,
        at: Mutex<Vec<(String, Option<std::time::SystemTime>)>>,
    }
    impl Sink for Stamps {
        fn event(&self, e: &Event<'_>) {
            if let Event::Phase { name } = e {
                let m = std::fs::metadata(&self.stage).and_then(|m| m.modified());
                self.at.lock().unwrap().push((name.to_string(), m.ok()));
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.delay = Duration::from_millis(20);
    rio.timing.activity_every = Duration::from_millis(10);
    let mut bytes = good();
    bytes.resize(16 << 20, 0);
    let sink = Stamps {
        stage: stage.clone(),
        at: Mutex::default(),
    };
    let mux = writes(bytes, true);
    let _ = run_staged(&target, &stage, &sink, &Halt::new(), &rio, mux);
    let at = sink.at.lock().unwrap().clone();
    let copy = at.iter().position(|(n, _)| n == "copy").expect("copied");
    let sync = at[copy..]
        .iter()
        .find(|(n, _)| n == "sync")
        .expect("synced");
    assert_ne!(
        at[copy].1, sync.1,
        "no holder progress visible on the stage"
    );
}

// The mux's final flush changes neither size nor mtime: its progress must move the file a
// lock waiter watches.
#[test]
fn a_remux_holder_stays_observable_during_the_muxs_final_flush() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Movie.mkv.partial");
    std::fs::write(&path, good()).unwrap();
    let dest = format!("mkv://{}", path.display());
    let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    let op = Halt::new();
    let halt = EngineHalt::new(&op, None);
    let events = Events::default();
    let stamps = with_mux_beat(&dest, &events, &halt, &rio, |sink| {
        let mut stamps = Vec::new();
        for n in 1..=10 {
            sink.progress(&activity("sync", n, 10));
            std::thread::sleep(Duration::from_millis(20));
            stamps.push(std::fs::metadata(&path).unwrap().modified().unwrap());
        }
        stamps
    });
    assert!(stamps.windows(2).any(|w| w[0] != w[1]), "{stamps:?}");
}

// The stage's lock goes with the stage, although removing the file on the share then hangs.
#[test]
fn a_hung_share_does_not_keep_the_stages_lock() {
    let dir = tempfile::tempdir().unwrap();
    let (target, _) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.write.short = true;
    rio.timing.cleanup_wait = Duration::from_millis(200);
    rio.remover = |path| {
        if path.ends_with("Movie.mkv.partial") {
            std::thread::sleep(Duration::from_secs(1));
        }
        std::fs::remove_file(path)
    };
    let mux = writes(good(), true);
    let sink = Events::default();
    run_staged(&target, &stage, &sink, &Halt::new(), &rio, mux).unwrap_err();
    assert!(!sidecar_for(&stage).exists(), "the stage's lock is held");
}

// Stops once a call on the share hangs; holds when that began.
struct StopOnHang(&'static Mutex<Option<Instant>>);
impl Sink for StopOnHang {
    fn should_cancel(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }
}

// The first call hangs until `release`, noting when it began.
fn hang_once(hung: &Mutex<Option<Instant>>, release: &AtomicBool) {
    let mut at = hung.lock().unwrap();
    if at.is_some() {
        return;
    }
    *at = Some(Instant::now());
    drop(at);
    while !release.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

// The target's lock stays until the abandoned removal ends: it could take a later remux's file.
#[test]
fn a_stop_ends_a_hung_removal_on_the_targets_share() {
    static HUNG: Mutex<Option<Instant>> = Mutex::new(None);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.timing.cleanup_wait = Duration::from_millis(200);
    rio.remover = |path| {
        if path.ends_with("Movie.mkv.partial") {
            hang_once(&HUNG, &RELEASE);
        }
        std::fs::remove_file(path)
    };
    cancel_later(|| RELEASE.store(true, Ordering::SeqCst), STOP_LATENCY * 10);
    let mux = writes(good(), true);
    let sink = StopOnHang(&HUNG);
    let e = run_staged(&target, &stage, &sink, &Halt::new(), &rio, mux).unwrap_err();
    let landed = Instant::now();
    assert!(libfreemkv::is_halt(&e), "{e}");
    let began = HUNG.lock().unwrap().expect("it hung");
    assert!(landed.saturating_duration_since(began) < STOP_LATENCY);
    assert!(
        sidecar_for(&target).exists(),
        "the lock went before the removal it covers"
    );
    RELEASE.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    while sidecar_for(&target).exists() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    untouched(&target, mtime);
    assert!(!stage.exists(), "the stage is left behind");
}

#[test]
fn a_stop_ends_a_hung_open_on_the_targets_share() {
    static HUNG: Mutex<Option<Instant>> = Mutex::new(None);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let (target, mtime) = old_target(dir.path());
    let stage = dir.path().join("7.mkv.partial");
    let mut rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    rio.opener = |path| {
        if path.ends_with("Movie.mkv.partial") {
            hang_once(&HUNG, &RELEASE);
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
    };
    cancel_later(|| RELEASE.store(true, Ordering::SeqCst), STOP_LATENCY * 10);
    let mux = writes(good(), true);
    let sink = StopOnHang(&HUNG);
    let e = run_staged(&target, &stage, &sink, &Halt::new(), &rio, mux).unwrap_err();
    let landed = Instant::now();
    assert!(libfreemkv::is_halt(&e), "{e}");
    let began = HUNG.lock().unwrap().expect("it hung");
    assert!(landed.saturating_duration_since(began) < STOP_LATENCY);
    RELEASE.store(true, Ordering::SeqCst);
    untouched(&target, mtime);
    assert!(!stage.exists(), "the stage is left behind");
}

// A remux queued on the target watches `<target>.partial`: it must change while this one
// waits for its stage.
#[test]
fn a_remux_waiting_for_its_stage_shows_progress_beside_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Movie.mkv");
    let stage = dir.path().join("7.mkv.partial");
    let held = ArtifactLock::acquire(&stage, &[], &Halt::new()).unwrap();
    let mut theirs = vec![0u8];
    std::fs::write(&stage, &theirs).unwrap();
    let (t, s) = (target.clone(), stage.clone());
    let waiter = std::thread::spawn(move || {
        let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
        let mux = writes(good(), true);
        run_staged(&t, &s, &Events::default(), &Halt::new(), &rio, mux)
    });
    let beside = partial_path(&target);
    let mut stamps = Vec::new();
    let t0 = Instant::now();
    while stamps.len() < 2 && t0.elapsed() < Duration::from_secs(5) {
        theirs.push(0);
        std::fs::write(&stage, &theirs).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(m) = std::fs::metadata(&beside).and_then(|m| m.modified())
            && !stamps.contains(&m)
        {
            stamps.push(m);
        }
    }
    held.delete().unwrap();
    waiter.join().unwrap().expect("lands");
    assert_eq!(stamps.len(), 2, "no progress beside the target");
    assert_eq!(std::fs::read(&target).unwrap(), good());
    assert!(!beside.exists() && !stage.exists());
}

#[cfg(unix)]
#[test]
fn a_busy_stage_that_is_the_targets_partial_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&lib, &link).unwrap();
    let (target, _) = old_target(&lib);
    let stage = link.join("Movie.mkv.partial");
    let held = ArtifactLock::acquire(&stage, &[], &Halt::new()).unwrap();
    std::fs::write(&stage, b"theirs").unwrap();
    let rio = FakeIo::new(SyncPlan::default(), ReadPlan::default());
    let muxed = AtomicBool::new(false);
    let e = run_staged(
        &target,
        &stage,
        &Events::default(),
        &Halt::new(),
        &rio,
        |_| {
            muxed.store(true, Ordering::SeqCst);
            Ok(outcome(true))
        },
    )
    .unwrap_err();
    assert_eq!(
        crate::error_code(&e),
        Some(libfreemkv::error::E_REMUX_STAGING_INVALID),
        "{e}"
    );
    assert!(!muxed.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&stage).unwrap(), b"theirs");
    held.delete().unwrap();
}
