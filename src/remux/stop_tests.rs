//! Stop on the remux path (stop design v5 §4.2, §4.4, §4.5; §5.4 ET12-ET17, ET19-ET22).
//! Per spec; do not change without a spec citation proving otherwise.
//!
//! `FakeIo` scales time: a production 60 s stall window is 1 s here, so a 200 ms sleep
//! overshoot between two progress steps stays inside it. Its
//! `sync` keeps libfreemkv's `durable_sync_file` contract (LP19): it reports each piece,
//! fails `SyncTimeout` only after its window with no piece, and ends `Halted` on a cancel.

use super::tests::{job, mkv, outcome, title, writes};
use super::*;
use crate::image::open_image_with;
use crate::sink::Progress;
use crate::test_fixtures::{Answer, Calls, Fx, K1, K2, StopWhen, bd_image, factory};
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

impl ReadPlan {
    fn slow(chunk: usize, delay: Duration) -> Self {
        Self {
            chunk,
            delay,
            block_after: None,
        }
    }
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

struct FakeIo {
    timing: RemuxTiming,
    sync: SyncPlan,
    read: ReadPlan,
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
    /// Syncs and reads at once.
    fn plain() -> Self {
        Self::new(SyncPlan::default(), ReadPlan::default())
    }

    /// A sync of `pieces`, `gap` apart.
    fn syncing(pieces: u64, gap: Duration) -> Self {
        let plan = SyncPlan {
            pieces,
            gap,
            ..SyncPlan::default()
        };
        Self::new(plan, ReadPlan::default())
    }

    /// Reads of `chunk` bytes, `delay` before each.
    fn reading(chunk: usize, delay: Duration) -> Self {
        Self::new(SyncPlan::default(), ReadPlan::slow(chunk, delay))
    }

    /// Reads that hang once `bytes` were read.
    fn hanging_after(bytes: u64) -> Self {
        let mut rio = Self::reading(16, Duration::ZERO);
        rio.read.block_after = Some(bytes);
        rio
    }

    fn new(sync: SyncPlan, read: ReadPlan) -> Self {
        Self {
            timing: RemuxTiming {
                verify_stall: WINDOW,
                activity_every: Duration::from_millis(10),
                lock_beat: Duration::from_millis(10),
                cleanup_wait: Duration::from_secs(5),
            },
            sync,
            read,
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
                    if halt.is_cancelled() {
                        self.dir_halted.store(true, Ordering::SeqCst);
                        return Err(libfreemkv::Error::Halted.into());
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
                if halt.is_cancelled() {
                    return Err(libfreemkv::Error::Halted.into());
                }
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
            await_flag(&self.release);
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

/// A front end that keeps what it is told, and stops when `cancel` is set.
#[derive(Default)]
struct Watch {
    progress: Mutex<Vec<(Progress, Instant)>>,
    phases: Mutex<Vec<String>>,
    lines: Mutex<Vec<String>>,
    verdicts: AtomicUsize,
    replaced: AtomicUsize,
    cancel: AtomicBool,
    /// The phase whose start sets `cancel`.
    cancel_at: Option<&'static str>,
}

impl Sink for Watch {
    fn progress(&self, p: &Progress) {
        let row = (p.clone(), Instant::now());
        self.progress.lock().unwrap().push(row);
    }
    fn log(&self, _level: Level, msg: &str) {
        self.lines.lock().unwrap().push(msg.to_string());
    }
    fn event(&self, e: &Event<'_>) {
        match e {
            Event::Phase { name } => {
                self.phases.lock().unwrap().push(name.to_string());
                if self.cancel_at == Some(*name) {
                    self.cancel.store(true, Ordering::SeqCst);
                }
            }
            Event::Verify { .. } => {
                self.verdicts.fetch_add(1, Ordering::SeqCst);
            }
            Event::Replaced { .. } => {
                self.replaced.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }
    fn should_cancel(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl Watch {
    fn cancelling_at(phase: &'static str) -> Self {
        Self {
            cancel_at: Some(phase),
            ..Self::default()
        }
    }

    /// The `(bytes_done, bytes_total, at)` of each progress call of `pass`.
    fn of(&self, pass: &str) -> Vec<(u64, u64, Instant)> {
        let rows = self.progress.lock().unwrap();
        rows.iter()
            .filter(|(p, _)| p.pass == pass)
            .map(|(p, at)| (p.bytes_done, p.bytes_total, *at))
            .collect()
    }
}

fn good() -> Vec<u8> {
    mkv(600.0, Some(598), 1)
}

/// A folder of its own for the remux to `Movie.mkv`.
struct Movie {
    dir: tempfile::TempDir,
    target: PathBuf,
    /// When the movie already there was written.
    mtime: Option<std::time::SystemTime>,
}

impl Movie {
    /// Nothing there yet.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            target: dir.path().join("Movie.mkv"),
            dir,
            mtime: None,
        }
    }

    /// An old one is there.
    fn old() -> Self {
        let mut movie = Self::new();
        std::fs::write(&movie.target, b"old").unwrap();
        movie.mtime = Some(movie.modified());
        movie
    }

    fn modified(&self) -> std::time::SystemTime {
        std::fs::metadata(&self.target).unwrap().modified().unwrap()
    }

    /// A remux of a ten-minute title through `rio`, `mux` standing in for its mux.
    fn remux(
        &self,
        sink: &dyn Sink,
        op: &Halt,
        rio: &dyn RemuxIo,
        mux: impl FnOnce(&str) -> io::Result<libfreemkv::MuxOutcome>,
    ) -> io::Result<RemuxReport> {
        let halt = EngineHalt::new(op, None).with_sink(sink);
        let job = job(self.target.clone(), true);
        land_verified(&job, 0, &title(600.0), sink, &halt, rio, mux)
    }

    /// As [`Movie::remux`], of a mux that writes a whole title.
    fn land(&self, sink: &dyn Sink, op: &Halt, rio: &dyn RemuxIo) -> io::Result<RemuxReport> {
        self.remux(sink, op, rio, writes(good(), true))
    }

    /// The job of a remux of title 1 of a two-title image, which is written beside the target.
    fn job_of_image(&self) -> (Fx, RemuxJob) {
        let fx = bd_image(&[Some(K1), Some(K2)], 2);
        let job = RemuxJob {
            iso: ImageSource::Iso(fx.write(self.dir.path(), "d.iso")),
            title: Some(1),
            ..job(self.target.clone(), true)
        };
        (fx, job)
    }

    /// The target's `.lock`, held by another remux.
    fn lock_held(&self) -> Cleanup {
        Cleanup {
            partial: None,
            lock: Some(ArtifactLock::acquire(&self.target, &[], &Halt::new()).unwrap()),
            remove: OsRemuxIo.remover(),
            wait: Duration::from_secs(5),
        }
    }

    #[track_caller]
    fn nothing_beside(&self, case: &str) {
        let partial = partial_path(&self.target);
        assert!(!partial.exists(), "{case}: .partial left behind");
        let lock = sidecar_for(&self.target);
        assert!(!lock.exists(), "{case}: .lock left behind");
    }

    /// "`.partial` removed; target bytes and mtime unchanged; no `.lock` left" (ET14, ET16).
    #[track_caller]
    fn untouched(&self, case: &str) {
        assert_eq!(std::fs::read(&self.target).unwrap(), b"old", "{case}");
        assert_eq!(Some(self.modified()), self.mtime, "{case}");
        self.nothing_beside(case);
    }

    /// The remux was stopped, and the movie is [`untouched`](Movie::untouched).
    #[track_caller]
    fn stopped(&self, result: io::Result<RemuxReport>, case: &str) {
        let e = result.unwrap_err();
        assert!(libfreemkv::is_halt(&e), "{case}: {e}");
        self.untouched(case);
    }

    /// The remux failed with `code`, and the movie is [`untouched`](Movie::untouched).
    #[track_caller]
    fn failed(&self, result: io::Result<RemuxReport>, code: u16) {
        let e = result.unwrap_err();
        assert_eq!(crate::error_code(&e), Some(code), "{e}");
        self.untouched(&e.to_string());
    }
}

/// The keys of [`Movie::job_of_image`]'s image.
fn online() -> libfreemkv::KeySourceFactory {
    factory(&[(Answer::Online, &[K1, K2])], &Calls::default())
}

fn cancel_later(flag: impl FnOnce() + Send + 'static, after: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(after);
        flag();
    });
}

/// Waits until `flag` is set.
fn await_flag(flag: &AtomicBool) {
    while !flag.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until the `.lock` of `target` is there, or is gone.
fn await_lock(target: &Path, there: bool, at_most: Duration) {
    let t0 = Instant::now();
    while sidecar_for(target).exists() != there && t0.elapsed() < at_most {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sidecar_for(target).exists(), there);
}

// ── The lock on the target ──

// ET12 `remux_takes_target_lock` — §4.2: "`land_verified` … takes `<target>.lock` … **before**
// creating `.partial`, so two remuxes of one library file cannot interleave."
#[test]
fn remux_takes_target_lock() {
    let movie = Movie::new();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let second_muxed = AtomicBool::new(false);
    std::thread::scope(|s| {
        let go = go; // a failed check drops it, which ends the wait below
        let first = s.spawn(|| {
            movie.remux(&Watch::default(), &Halt::new(), &OsRemuxIo, move |dest| {
                let done = writes(good(), true)(dest);
                wait.recv().unwrap(); // holds the lock with `.partial` written
                done
            })
        });
        await_lock(&movie.target, true, Duration::from_secs(30));
        let second = s.spawn(|| {
            movie.remux(&Watch::default(), &Halt::new(), &OsRemuxIo, |dest| {
                second_muxed.store(true, Ordering::SeqCst);
                writes(mkv(600.0, Some(597), 2), true)(dest)
            })
        });
        std::thread::sleep(Duration::from_millis(300));
        let muxed = second_muxed.load(Ordering::SeqCst);
        go.send(()).unwrap();
        assert!(!muxed, "two writers on <target>.partial");
        first.join().unwrap().expect("the first lands");
        let second = second.join().unwrap().expect("the second follows it");
        assert_eq!(second.verified.tracks.len(), 2, "the second's output");
    });
    movie.nothing_beside("both landed");
}

// ET12, the other arm — T10 (§3.1): "`TimedOut{artifact_lock}` (E9073)" after the window with
// no progress from a frozen holder.
#[test]
fn remux_lock_wait_times_out_on_a_frozen_holder() {
    let movie = Movie::old();
    let held = movie.lock_held();
    let muxed = AtomicBool::new(false);
    let rio = FakeIo::plain();
    let result = movie.remux(&Watch::default(), &Halt::new(), &rio, |_| {
        muxed.store(true, Ordering::SeqCst);
        Ok(outcome(true))
    });
    assert!(!muxed.load(Ordering::SeqCst));
    assert!(!partial_path(&movie.target).exists());
    drop(held);
    movie.failed(result, libfreemkv::error::E_TIMED_OUT);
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
    let got = Mutex::new(None);
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            let lock = ArtifactLock::acquire(&iso, &[&mf], &Halt::new());
            *got.lock().unwrap() = Some(Instant::now());
            lock
        });
        let mut early = false;
        for i in 0..10u64 {
            map.record(i * 2048, 2048, crate::SectorStatus::Finished)
                .unwrap();
            map.flush().unwrap(); // the real tmp + rename
            std::thread::sleep(Duration::from_millis(50));
            early |= got.lock().unwrap().is_some();
        }
        let released = Instant::now();
        drop(held);
        let lock = waiter.join().unwrap().expect("acquires once released");
        assert!(!early, "acquired while held");
        assert!(got.lock().unwrap().unwrap() >= released);
        assert_eq!(lock.path(), sidecar_for(&iso));
    });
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
            if let Event::Phase { name } = e
                && let Ok(m) = std::fs::metadata(&self.partial).and_then(|m| m.modified())
            {
                self.at.lock().unwrap().push((name.to_string(), m));
            }
        }
    }
    let movie = Movie::new();
    let mut rio = FakeIo::syncing(10, Duration::from_millis(20));
    rio.read = ReadPlan::slow(8, Duration::from_millis(5));
    let sink = Stamps {
        partial: partial_path(&movie.target),
        at: Mutex::default(),
    };
    movie.land(&sink, &Halt::new(), &rio).unwrap();
    let at = sink.at.lock().unwrap();
    let names: Vec<&str> = at.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["sync", "verify", "replace"]);
    assert_ne!(at[0].1, at[1].1, "no progress visible during the sync");
    assert_ne!(at[1].1, at[2].1, "no progress visible during the verify");
}

// The mux's final flush changes neither size nor mtime: its progress must move the file a
// lock waiter watches.
#[test]
fn a_remux_holder_stays_observable_during_the_muxs_final_flush() {
    let movie = Movie::new();
    let path = partial_path(&movie.target);
    std::fs::write(&path, good()).unwrap();
    let dest = format!("mkv://{}", path.display());
    let op = Halt::new();
    let halt = EngineHalt::new(&op, None);
    let (events, rio) = (Watch::default(), FakeIo::plain());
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

// ── A Stop ──

// ET14 `remux_cancel_via_op_token_keeps_guarantees` — §4.2: "Cancel guarantees kept exactly,
// whether the cancel comes from `should_cancel` or the op token".
#[test]
fn remux_cancel_via_op_token_keeps_guarantees() {
    let (movie, op) = (Movie::old(), Halt::new());
    let result = movie.remux(&Watch::default(), &op, &OsRemuxIo, |dest| {
        writes(good(), true)(dest)?;
        op.cancel(); // mid-mux: the mux stops incomplete
        Ok(outcome(false))
    });
    movie.stopped(result, "mid-mux");
}

// ET14 on the real path: the op token reaches the mux itself (no Sink cancel at all).
#[test]
fn remux_iso_with_op_token_stops_the_real_mux() {
    struct CancelAtMux(Halt);
    impl Sink for CancelAtMux {
        fn event(&self, e: &Event<'_>) {
            if matches!(e, Event::Phase { name: "mux" }) {
                self.0.cancel();
            }
        }
    }
    let (movie, op) = (Movie::old(), Halt::new());
    let (_fx, job) = movie.job_of_image();
    let result = remux_iso_sources(&job, online(), &CancelAtMux(op.clone()), &op);
    movie.stopped(result, "the real mux");
}

// ET16 `remux_should_cancel_still_cancels_everywhere` — §4.4: `Sink::should_cancel` is
// "observed during the mux **and** during the durable sync, the lock wait and verify".
// The legacy `remux_iso` (no `Halt`) runs exactly this: a never-cancelled op token.
#[test]
fn remux_should_cancel_still_cancels_everywhere() {
    let movie = Movie::old();
    let w = Watch::default();
    let result = movie.remux(&w, &Halt::new(), &OsRemuxIo, |dest| {
        writes(good(), true)(dest)?;
        w.cancel.store(true, Ordering::SeqCst);
        Ok(outcome(false))
    });
    movie.stopped(result, "mid-mux");

    // Cancels `w` 100 ms on; when it did.
    let flip = |w: &Arc<Watch>| {
        let at = Arc::new(Mutex::new(None));
        let (w, set) = (w.clone(), at.clone());
        cancel_later(
            move || {
                *set.lock().unwrap() = Some(Instant::now());
                w.cancel.store(true, Ordering::SeqCst);
            },
            Duration::from_millis(100),
        );
        at
    };
    // Blocked in the sync for three windows, or in the verify for good.
    let mut reads = FakeIo::hanging_after(16);
    reads.timing.verify_stall = Duration::from_secs(30);
    for (case, rio, in_sync) in [
        ("the durable sync", FakeIo::syncing(2, WINDOW * 3), true),
        ("the verify", reads, false),
    ] {
        let w = Arc::new(Watch::default());
        let at = flip(&w);
        let result = movie.land(&*w, &Halt::new(), &rio);
        let landed = Instant::now();
        let at = at.lock().unwrap().expect("the cancel was flipped");
        let took = landed.saturating_duration_since(at);
        assert!(took < STOP_LATENCY, "{case}: the Stop waited it out");
        assert_eq!(rio.in_sync.load(Ordering::SeqCst), in_sync, "{case}");
        assert_eq!(w.verdicts.load(Ordering::SeqCst), 0, "{case}");
        movie.stopped(result, case);
    }

    // Waiting for the sidecar lock: nothing is muxed.
    let held = movie.lock_held();
    let w = Arc::new(Watch::default());
    flip(&w);
    let muxed = AtomicBool::new(false);
    let result = movie.remux(&*w, &Halt::new(), &FakeIo::plain(), |_| {
        muxed.store(true, Ordering::SeqCst);
        Ok(outcome(true))
    });
    assert!(!muxed.load(Ordering::SeqCst));
    drop(held);
    movie.stopped(result, "the lock wait");
}

// ET17 `remux_preempt_then_requeue_same_target` — §4.2: "The lock is released before
// `remux_iso` returns, so a canceller that immediately re-queues the same target … can
// acquire it at once."
#[test]
fn remux_preempt_then_requeue_same_target() {
    let (movie, never) = (Movie::old(), Halt::new());
    let (fx, job) = movie.job_of_image();
    let preempted = remux_iso_sources(&job, online(), &Watch::cancelling_at("mux"), &never);
    movie.stopped(preempted, "pre-empted");
    let t0 = Instant::now();
    let r = remux_iso_sources(&job, online(), &crate::NoopSink, &never).expect("it lands");
    assert!(t0.elapsed() < Duration::from_secs(10), "the lock was free");
    assert!(r.replaced);
    let landed = verify_mkv(&movie.target, &fx.disc.titles[1]).unwrap();
    assert_eq!(landed.tracks.len(), r.verified.tracks.len());
    movie.nothing_beside("re-queued");
}

// §4.2: "ST-E1 adds … `mux_image_titles_with(.., &Halt)`; the old functions call them with a
// never-cancelled private `Halt`".
#[test]
fn mux_image_titles_with_honours_the_op_token() {
    let movie = Movie::new();
    let (_fx, job) = movie.job_of_image();
    let opened = open_image_with(&job.iso, OpenImageOptions::resolve(online())).unwrap();
    let out = movie.dir.path().join("t1.mkv");
    let dest = |_: usize| format!("mkv://{}", out.display());
    let op = Halt::new();
    op.cancel();
    let plan = MuxPlan::new(vec![1]);
    let stopped = mux_image_titles_with(&opened, &plan, &dest, &crate::NoopSink, &op);
    assert_eq!(stopped, RipOutcome::Halted);
    assert!(!out.exists());
    let muxed = mux_image_titles(&opened, &plan, &dest, &crate::NoopSink);
    assert_eq!(muxed, RipOutcome::Ok { titles_written: 1 });
    assert!(out.exists());
}

// §2.6: "**Done after Stop** only if the commit … happened before `t_cancel`" — the rename is
// the commit, so a Stop that lands before it is Halted with the target untouched.
#[test]
fn a_stop_before_the_rename_leaves_the_target() {
    let movie = Movie::old();
    let sink = Watch::cancelling_at("replace");
    let result = movie.land(&sink, &Halt::new(), &OsRemuxIo);
    movie.stopped(result, "before the rename");
}

// §2.6 and §4.4: a Stop during the folder sync lands after the rename committed, so it cuts
// only the sync short and the remux is Done. Nor can a folder sync that fails undo the rename.
// The warning names a Stop only when it was one.
#[cfg(unix)]
#[test]
fn a_stop_or_failure_after_the_rename_is_done_with_a_warning() {
    let op = Halt::new();
    let stop = DirSync::Stop(op.clone());
    for (case, op, dir_sync, warning) in [
        ("a Stop", op, stop, "stopped during the folder sync"),
        (
            "a failure",
            Halt::new(),
            DirSync::Fail,
            "its folder sync failed",
        ),
    ] {
        let (movie, sink) = (Movie::old(), Watch::default());
        let mut rio = FakeIo::plain();
        rio.dir_sync = dir_sync;
        let r = movie.land(&sink, &op, &rio).expect("the rename committed");
        assert_eq!(rio.dir_halted.load(Ordering::SeqCst), op.is_cancelled());
        assert!(r.replaced, "{case}");
        assert_eq!(sink.replaced.load(Ordering::SeqCst), 1, "{case}");
        assert_eq!(std::fs::read(&movie.target).unwrap(), good(), "{case}");
        movie.nothing_beside(case);
        let said = sink.lines.lock().unwrap().join("\n");
        assert!(said.contains(warning), "{case}: {said}");
        let both = said.contains("stopped during") && said.contains("sync failed");
        assert!(!both, "{case}: {said}");
    }
}

// A share that holds the mtime bump (it writes back first) holds neither a Stop nor the stall
// timer, in the sync and in the verify.
#[test]
fn a_stop_is_seen_while_a_lock_beat_hangs() {
    for (pass, mut rio) in [
        ("sync", FakeIo::syncing(200, Duration::from_millis(10))),
        ("verify", FakeIo::reading(8, Duration::from_millis(20))),
    ] {
        rio.toucher = |_| std::thread::sleep(Duration::from_secs(3));
        let (movie, op) = (Movie::old(), Halt::new());
        let after = Duration::from_millis(100);
        let t0 = Instant::now();
        let stop = op.clone();
        cancel_later(move || stop.cancel(), after);
        let result = movie.land(&Watch::default(), &op, &rio);
        let took = t0.elapsed();
        assert!(took < after + STOP_LATENCY, "{pass}: took {took:?}");
        movie.stopped(result, pass);
    }
}

// A Stop returns although removing the partial file hangs, as on a dead share. The target's lock
// stays until that removal ends: it could take a later remux's file.
#[test]
fn a_stop_returns_although_the_cleanup_hangs() {
    static RELEASE: AtomicBool = AtomicBool::new(false);
    let (movie, op) = (Movie::old(), Halt::new());
    let mut rio = FakeIo::plain();
    rio.timing.cleanup_wait = Duration::from_millis(200);
    rio.remover = |path| {
        await_flag(&RELEASE);
        std::fs::remove_file(path)
    };
    cancel_later(|| RELEASE.store(true, Ordering::SeqCst), STOP_LATENCY * 10);
    let mut stopped_at = None;
    let result = movie.remux(&Watch::default(), &op, &rio, |dest| {
        writes(good(), true)(dest)?;
        stopped_at = Some(Instant::now());
        op.cancel();
        Ok(outcome(false))
    });
    let waited = stopped_at.expect("the mux ran").elapsed();
    let at_most = STOP_LATENCY + Duration::from_millis(500);
    assert!(waited < at_most, "{waited:?}");
    let locked = sidecar_for(&movie.target).exists();
    assert!(locked, "the lock went before the removal it covers");
    RELEASE.store(true, Ordering::SeqCst);
    await_lock(&movie.target, false, Duration::from_secs(5));
    movie.stopped(result, "the cleanup hangs");
}

#[test]
fn a_stop_ends_a_hung_open_on_the_targets_share() {
    // When the open began to hang: the Sink stops from then on.
    static HUNG: Mutex<Option<Instant>> = Mutex::new(None);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    let movie = Movie::old();
    let mut rio = FakeIo::plain();
    rio.opener = |path| {
        *HUNG.lock().unwrap() = Some(Instant::now());
        await_flag(&RELEASE);
        std::fs::File::open(path)
    };
    cancel_later(|| RELEASE.store(true, Ordering::SeqCst), STOP_LATENCY * 10);
    let sink = StopWhen(|| HUNG.lock().unwrap().is_some());
    let result = movie.land(&sink, &Halt::new(), &rio);
    let landed = Instant::now();
    let began = HUNG.lock().unwrap().expect("it hung");
    assert!(landed.saturating_duration_since(began) < STOP_LATENCY);
    RELEASE.store(true, Ordering::SeqCst);
    movie.stopped(result, "the open hangs");
}

// ── Progress, and a stall ──

// ET13 `remux_durable_sync_is_stall_based_and_stoppable` — T12b: "E9056 only on a true 60 s
// stall; Stop → `Halted`"; §5.0: "(a) progresses" at 0.2 × window for over 3 windows.
#[test]
fn remux_durable_sync_is_stall_based_and_stoppable() {
    let sink = Watch::default();
    let slow = FakeIo::syncing(16, WINDOW / 5);
    let t0 = Instant::now();
    let landed = Movie::new().land(&sink, &Halt::new(), &slow);
    landed.expect("a slow but progressing sync lands");
    assert!(t0.elapsed() > WINDOW * 2, "the sync ran past two windows");

    let movie = Movie::old();
    let mut stalls = FakeIo::syncing(4, Duration::ZERO);
    stalls.sync.stall_at = Some(1);
    let t0 = Instant::now();
    let result = movie.land(&sink, &Halt::new(), &stalls);
    assert!(t0.elapsed() < WINDOW + STALL_SLACK);
    movie.failed(result, libfreemkv::error::E_SYNC_TIMEOUT);

    let op = Halt::new();
    let mut stopped = FakeIo::syncing(4, Duration::from_secs(30));
    stopped.sync.stop = Some(op.clone());
    let result = movie.land(&sink, &op, &stopped);
    let landed = Instant::now();
    let at = stopped.sync_stopped.lock().unwrap();
    let at = at.expect("stopped inside the sync");
    assert!(landed.saturating_duration_since(at) < STOP_LATENCY);
    movie.stopped(result, "inside the sync");
}

// ET19 `remux_sync_emits_activity_while_healthy` — §4.4: `"sync"` progress "on **every**
// increase of `bytes_done`, rate-limited"; "`Event::Phase { name: "sync" }` (**new name**)".
#[test]
fn remux_sync_emits_activity_while_healthy() {
    let w = Watch::default();
    let rio = FakeIo::syncing(40, Duration::from_millis(20));
    Movie::new().land(&w, &Halt::new(), &rio).unwrap();
    let phases = w.phases.lock().unwrap();
    assert_eq!(*phases, ["mux", "sync", "verify", "replace"]);
    let sync = w.of("sync");
    assert!(sync.len() >= 10, "{} sync calls", sync.len());
    // Pieces land >= 20 ms apart and the rate limit is 10 ms: every piece is reported, so no
    // step skips one (bytes, not wall clock: scheduler stalls delay both sides alike).
    let piece = (good().len() as u64).div_ceil(40);
    assert!(sync[0].0 <= piece, "a silent first piece");
    for p in sync.windows(2) {
        assert!(p[0].0 < p[1].0, "bytes_done is monotonic");
        assert!(p[1].0 - p[0].0 <= piece, "a silent gap");
    }
    let (done, total, _) = *sync.last().unwrap();
    assert_eq!(done, total, "the phase ends at the file length");
}

// ET20 `remux_sync_stall_goes_silent_then_fails` — §4.4: "no call while no bytes become
// durable. A truly stalled flush is silent … T12b fails with E9056 after 60 s".
#[test]
fn remux_sync_stall_goes_silent_then_fails() {
    let (movie, w) = (Movie::old(), Watch::default());
    let mut rio = FakeIo::syncing(20, Duration::from_millis(10));
    rio.sync.stall_at = Some(5);
    let result = movie.land(&w, &Halt::new(), &rio);
    let sync = w.of("sync");
    let (done, total, _) = *sync.last().unwrap();
    assert!(done < total && sync.len() <= 5, "progress after the stall");
    movie.failed(result, libfreemkv::error::E_SYNC_TIMEOUT);
}

// ET21 `remux_verify_emits_activity_while_healthy` — §4.5: "a counting reader that adds
// each successful read's byte count … Seeks do not count."
#[test]
fn remux_verify_emits_activity_while_healthy() {
    let (movie, w) = (Movie::new(), Watch::default());
    let rio = FakeIo::reading(8, Duration::from_millis(15));
    movie.land(&w, &Halt::new(), &rio).unwrap();
    let verify = w.of("verify");
    assert!(verify.len() >= 5, "{} verify calls", verify.len());
    // Polled reports carry scheduler jitter: the gap bound is a few windows (a silent verify
    // shows none for its whole run), so a loaded runner's stall does not fail it.
    for p in verify.windows(2) {
        assert!(p[0].0 < p[1].0 && p[1].2 - p[0].2 < WINDOW * 4, "{p:?}");
    }
    let (done, total, _) = *verify.last().unwrap();
    assert_eq!(total, std::fs::metadata(&movie.target).unwrap().len());
    let returned = rio.returned.load(Ordering::SeqCst);
    assert!(done <= returned, "seeks add nothing");
}

// ET22 `remux_verify_stall_goes_silent_then_fails` — T30: "60 s with no bytes read →
// `TimedOut { op: "verify" }` (E9073); `.partial` removed; target untouched; cancel → `Halted`".
#[test]
fn remux_verify_stall_goes_silent_then_fails() {
    let (movie, w) = (Movie::old(), Watch::default());
    let t0 = Instant::now();
    let result = movie.land(&w, &Halt::new(), &FakeIo::hanging_after(32));
    assert!(t0.elapsed() < WINDOW + STALL_SLACK);
    let verify = w.of("verify");
    assert!(verify.iter().all(|v| v.0 <= 32), "progress after the block");
    movie.failed(result, libfreemkv::error::E_TIMED_OUT);
}

// §4.5 on the real path: remux's explicit sync "calls `durable_sync_file` directly with a
// closure onto the same Sink" — the production primitive reports the `.partial` durable.
#[test]
fn remux_real_sync_reports_through_the_sink() {
    let (movie, w) = (Movie::new(), Watch::default());
    let (_fx, mut job) = movie.job_of_image();
    job.replace = false;
    remux_iso_sources(&job, online(), &w, &Halt::new()).unwrap();
    let phases = w.phases.lock().unwrap();
    assert_eq!(*phases, ["open", "mux", "sync", "verify", "replace"]);
    let len = std::fs::metadata(&movie.target).unwrap().len();
    let (done, total, _) = *w.of("sync").last().expect("sync activity");
    assert_eq!((done, total), (len, len));
    let (done, total, _) = *w.of("verify").last().expect("verify activity");
    assert!(done > 0 && done <= total);
}

// Sync and verify report a speed, and sync a time left: a front end reads 0 as a stall.
// Verify reads only the header and the index, so it has no time left.
#[test]
fn remux_sync_and_verify_report_their_speed() {
    let w = Watch::default();
    let mut rio = FakeIo::syncing(40, Duration::from_millis(20));
    rio.read = ReadPlan::slow(8, Duration::from_millis(15));
    // Bytes past the segment are ignored by verify; they make the sync's rate measurable.
    let mut bytes = good();
    bytes.resize(64 << 10, 0);
    let result = Movie::new().remux(&w, &Halt::new(), &rio, writes(bytes, true));
    result.unwrap();
    let rows = w.progress.lock().unwrap();
    let of = |pass: &'static str| rows.iter().map(|r| &r.0).filter(move |p| p.pass == pass);
    assert!(
        of("sync").any(|p| p.speed_bps > 0 && p.eta_secs.is_some()),
        "{rows:?}"
    );
    assert!(of("verify").any(|p| p.speed_bps > 0), "{rows:?}");
    assert!(of("verify").all(|p| p.eta_secs.is_none()), "{rows:?}");
}
