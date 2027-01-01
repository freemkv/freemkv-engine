//! Driving the relocated recovery strategy from the engine.
//!
//! [`recover_to_iso`] is the disc→ISO half of a rip: it runs the multipass
//! sweep/patch dispatch ([`crate::recovery::copy`]) against a caller-provided
//! [`libfreemkv::SectorSource`] and reports progress through the engine [`Sink`].
//! The mux stage lives beside it ([`crate::mux_title`], [`crate::run_titles`],
//! [`crate::mux_image_titles`], [`crate::remux_iso`]); [`ProgressBridge`] adapts
//! libfreemkv `Event::Pass` progress to the [`Sink`].

use crate::job::{Job, RipMode};
use crate::recovery::{self, CopyOptions, CopyResult};
use crate::sink::{Level, Progress, Sink};

/// The run context the engine hands every libfreemkv stage: the op's `halt`, no events yet,
/// and the developer diagnostics read once from the environment.
pub(crate) fn ctx(halt: &libfreemkv::Halt) -> libfreemkv::Ctx {
    libfreemkv::Ctx::new(halt.clone()).with_diag(libfreemkv::Diag::from_env())
}

/// Stack for the engine's small helper threads (cancel pollers, the staged copy): they run a
/// Sink's `should_cancel` or a flat loop. The 2 MiB default is address space a 32-bit target
/// (the armv7 server image) runs short of, most of all for workers a Stop leaves running. Not
/// for the mux watcher: it runs a Sink's `progress` and `event`, whose depth is the front end's.
pub(crate) const SMALL_STACK: usize = 256 << 10;

// A named scoped thread on a [`SMALL_STACK`]. Panics like `Scope::spawn` if the OS refuses.
pub(crate) fn spawn_small<'scope, 'env, T: Send + 'scope>(
    s: &'scope std::thread::Scope<'scope, 'env>,
    name: &str,
    f: impl FnOnce() -> T + Send + 'scope,
) -> std::thread::ScopedJoinHandle<'scope, T> {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(SMALL_STACK)
        .spawn_scoped(s, f)
        .expect("failed to spawn thread")
}

// Sets `done` on every exit path, including a panic unwind, since a plain `store(true)` placed
// after the call is skipped by an unwind and the join would hang forever. Release: a watcher
// that Acquire-loads `true` sees everything the work sent before it returned.
pub(crate) struct SignalDone<'a>(pub(crate) &'a std::sync::atomic::AtomicBool);

impl Drop for SignalDone<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

// Wakes a parked watcher on every exit path. Declare it BEFORE the `SignalDone` guard: locals
// drop in reverse, so `done` is already set when the watcher wakes.
pub(crate) struct WakeOnDrop(pub(crate) std::thread::Thread);

impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.unpark();
    }
}

// How often the run's own watchers ask the Sink whether to stop.
pub(crate) const ASK_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

// Runs `f` while a small thread asks `stop` every `every`, and calls `cancel` once it says so.
pub(crate) fn watched<T>(
    thread: &str,
    every: std::time::Duration,
    stop: impl Fn() -> bool + Sync,
    cancel: impl Fn() + Sync,
    f: impl FnOnce() -> T,
) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Check once BEFORE starting: a watcher alone makes cancellation a race
    // the work can win on a small job. Only asking before work begins closes
    // that window — and it's obviously right not to start what's already stopped.
    if stop() {
        cancel();
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let watcher = spawn_small(s, thread, || {
            while !done.load(Ordering::Acquire) {
                if stop() {
                    return cancel();
                }
                std::thread::park_timeout(every);
            }
        });
        let _wake = WakeOnDrop(watcher.thread().clone());
        let _signal_done = SignalDone(&done);
        f()
    })
}

// Wires a halt token, not just the progress callback, so Stop is honoured even during a retry
// cooldown when no progress tick fires.
pub(crate) fn with_cancel_watcher<T>(
    sink: &dyn Sink,
    f: impl FnOnce(&std::sync::Arc<std::sync::atomic::AtomicBool>) -> T,
) -> T {
    let halt = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
    watched(
        "freemkv-cancel-watch",
        ASK_EVERY,
        || sink.should_cancel(),
        || halt.store(true, std::sync::atomic::Ordering::Relaxed),
        || f(&halt),
    )
}

// Bridges libfreemkv's `Event::Pass` progress onto the engine `Sink`, translating each
// tick (a Stop comes through the run's halt, which polls `should_cancel()`). `pub(crate)`
// so `crate::multipass::multipass_rip` reuses the same speed/ETA derivation.
pub(crate) struct ProgressBridge<'a> {
    sink: &'a dyn Sink,
    // The engine's ONE speed/ETA derivation. `event` takes `&self`, and the
    // library may hold the `&dyn Events` across threads, so guard the
    // estimator with a Mutex.
    speed: std::sync::Mutex<crate::speed::SpeedEstimator>,
}

impl<'a> ProgressBridge<'a> {
    // A fresh estimator per primitive call (`sweep`/`patch`/`copy`), so a new
    // pass's speed reading doesn't inherit the previous pass's smoothing state.
    pub(crate) fn new(sink: &'a dyn Sink) -> Self {
        ProgressBridge {
            sink,
            speed: std::sync::Mutex::new(crate::speed::SpeedEstimator::new()),
        }
    }
}

impl libfreemkv::Events for ProgressBridge<'_> {
    fn event(&self, e: &libfreemkv::Event<'_>) {
        if let libfreemkv::Event::Pass(p) = e {
            self.sink.event(&crate::sink::Event::Pass(p));
            self.report_at(std::time::Instant::now(), p);
        }
    }
}

impl ProgressBridge<'_> {
    // One pass tick at an injected `now`, so the speed derivation is testable.
    fn report_at(&self, now: std::time::Instant, p: &libfreemkv::progress::PassProgress) {
        // Borrowed, not allocated: this runs on every pass tick (about 4 a second).
        let pass: std::borrow::Cow<'static, str> = std::borrow::Cow::Borrowed(match p.kind {
            libfreemkv::progress::PassKind::Sweep => "sweep",
            libfreemkv::progress::PassKind::Scrape { .. } => "patch-scrape",
            libfreemkv::progress::PassKind::Trim { .. } => "patch-trim",
            libfreemkv::progress::PassKind::Mux => "mux",
            libfreemkv::progress::PassKind::Verify => "verify",
            libfreemkv::progress::PassKind::Extract => "extract",
        });
        // Derive speed/ETA ONCE, here — the front-end just formats it. Sweep's
        // work_done/work_total are the authoritative progress denominator.
        let (speed_bps, eta_secs) = {
            let mut speed = self.speed.lock().unwrap_or_else(|e| e.into_inner());
            // Patch passes read in bursts: a fixed window shows a burst instead of diluting it.
            speed.set_responsive(matches!(
                p.kind,
                libfreemkv::progress::PassKind::Scrape { .. }
                    | libfreemkv::progress::PassKind::Trim { .. }
            ));
            speed.set_between_files(!matches!(
                p.kind,
                libfreemkv::progress::PassKind::Sweep
                    | libfreemkv::progress::PassKind::Scrape { .. }
                    | libfreemkv::progress::PassKind::Trim { .. }
            ));
            speed.sample_at(now, p.work_done, p.work_total)
        };
        let progress = Progress {
            pass,
            bytes_done: p.work_done,
            bytes_total: p.work_total,
            // Damage only: permanently unreadable + queued-for-retry. NOT
            // `bytes_pending_total`, which folds in NonTried (unswept territory)
            // and would report ~12M "bad sectors" on a pristine disc's first tick.
            sectors_bad: p
                .bytes_unreadable_total
                .saturating_add(p.bytes_retryable_total)
                .div_ceil(crate::multipass::SECTOR_BYTES),
            speed_bps,
            eta_secs,
        };
        self.sink.progress(&progress);
    }
}

// Runs a library stage that reports `Event::Pass` through its `Ctx` (a folder extraction),
// the newest tick reaching `sink` through a [`ProgressBridge`]. A `Ctx` listener is `'static`
// and the sink is borrowed, so a scoped watcher carries the ticks across.
pub(crate) fn with_pass_events<T>(
    sink: &dyn Sink,
    events: Option<std::sync::Arc<dyn libfreemkv::Events>>,
    halt: &libfreemkv::Halt,
    f: impl FnOnce(&libfreemkv::Ctx) -> T,
) -> T {
    use libfreemkv::Events as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let latest = Arc::new(Mutex::new(None::<libfreemkv::progress::PassProgress>));
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let newest = latest.clone();
        let over = &done;
        // The default stack, not [`SMALL_STACK`]: it runs the Sink's `progress` and `event`.
        let watcher = s.spawn(move || {
            let bridge = ProgressBridge::new(sink);
            loop {
                // Read before the take: once it is true, the take below sees the last tick.
                let finished = over.load(Ordering::Acquire);
                let tick = newest.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(p) = tick {
                    bridge.event(&libfreemkv::Event::Pass(&p));
                }
                if finished {
                    break;
                }
                std::thread::park_timeout(std::time::Duration::from_millis(100));
            }
        });
        let _wake = WakeOnDrop(watcher.thread().clone());
        let _signal_done = SignalDone(&done);
        let ctx = ctx(halt).with_events(Arc::new(move |e: &libfreemkv::Event<'_>| {
            if let Some(own) = &events {
                own.event(e);
            }
            if let libfreemkv::Event::Pass(p) = *e {
                *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
            }
        }));
        f(&ctx)
    })
}

// A patch pass ended by a transport fault is `Ok` with its ranges still retryable, and
// `CopyResult` cannot say so: tell the front end, or it reads as disc damage.
pub(crate) fn report_wedge(sink: &dyn Sink, c: &CopyResult, halt: &crate::EngineHalt<'_>) {
    if !halt.wedged() {
        return;
    }
    sink.event(&crate::Event::Recovery(&crate::RecoveryEvent::PassDone {
        pass: 2,
        good: c.bytes_good,
        unreadable: c.bytes_unreadable,
        pending: c.bytes_pending,
        recovered: c.recovered_this_pass,
        wedged: true,
        halted: c.halted,
    }));
    sink.log(
        crate::Level::Warn,
        "the drive stopped answering reads (a fault, or no disc in it; not disc damage): check \
         the disc, power-cycle the drive and run again to resume",
    );
}

/// Recover `disc` (already scanned) to an ISO image at `iso_path`, reporting through `sink`.
/// `reader` is the sector source: a live drive session's reader, or an ISO to re-recover.
/// The [`RipMode`] on `job` selects one pass (it stops at the first read error) or multipass
/// (a sweep, then a patch pass on each re-run). Decryption is on unless `job.raw`.
///
/// Returns the byte counts and completion flags; the caller maps them into an
/// [`crate::Outcome`] after the mux. A transport fault ends a sweep with its error; a patch
/// pass it ends returns `Ok` and reports `wedged` in [`crate::RecoveryEvent::PassDone`].
pub fn recover_to_iso(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    sink: &dyn Sink,
) -> crate::Result<CopyResult> {
    let _awake = crate::KeepAwake::acquire();
    let bridge = ProgressBridge::new(sink);

    sink.log(
        Level::Info,
        &format!(
            "recover_to_iso: mode={:?} raw={} dest={}",
            job.mode,
            job.raw,
            iso_path.display()
        ),
    );

    with_cancel_watcher(sink, |halt| {
        let opts = CopyOptions {
            decrypt: crate::multipass::pass_should_decrypt(job.raw),
            multipass: matches!(job.mode, RipMode::Multi),
            progress: Some(&bridge),
            halt: Some(halt.clone()),
            keys: job.keys.clone(),
        };
        // The Sink probe makes every progress report a `should_cancel()` check.
        let halt = crate::EngineHalt::legacy(opts.halt.clone()).with_watched_sink(sink);
        let main_title = crate::multipass::progress_main_title(disc, job);
        let r = recovery::copy_titled(disc, reader, iso_path, &opts, &halt, main_title)?;
        report_wedge(sink, &r, &halt);
        Ok(r)
    })
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
