//! The one seam every front-end implements.
//!
//! `Sink` is how the engine talks to the outside world without printing. The
//! CLI's impl prints; a server's updates its job state; a desktop UI marshals
//! to its UI thread. It also carries cancellation: the engine polls
//! [`Sink::should_cancel`] and passes a Stop on to libfreemkv as its `Halt` token.

use crate::engine_halt::EngineHalt;

/// Severity of a diagnostic line. Front-ends map this to colour / log level;
/// the engine never decides presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

/// A progress tick during a rip. DERIVED data — `speed_bps` and `eta_secs`
/// are computed ONCE by the engine (one smoothing algorithm, one
/// remaining-bytes/speed formula) and never re-derived per front-end.
///
/// A front-end may still format `eta_secs`/`speed_bps` however it likes
/// (`"1:23"` vs `"0:01:23"`, MB/s vs Mb/s) — that's real presentation choice
/// with no correctness content. What must NOT happen is a front-end
/// recomputing the ETA from raw byte deltas itself.
///
/// All byte counts are of the *current* operation unless noted.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// Stable key of the current pass, for a front-end to localize: `"sweep"`,
    /// `"patch-scrape"`, `"patch-trim"`, `"mux"`, `"sync"`, `"verify"`, `"copy"`,
    /// `"extract"`.
    /// `Cow` so the fixed keys cost no allocation: a pass reports about 4 times a second.
    pub pass: std::borrow::Cow<'static, str>,
    /// Bytes completed in the current operation.
    pub bytes_done: u64,
    /// Total bytes the current operation expects (0 if not yet known).
    pub bytes_total: u64,
    /// Sectors that could not be read so far this job.
    pub sectors_bad: u64,
    /// Throughput in bytes/sec, engine-smoothed (not an instant raw delta —
    /// see the struct doc). 0 until measurable.
    pub speed_bps: u64,
    /// Estimated seconds remaining for the current operation, engine-computed. `None` until
    /// a rate is measurable (the first tick) and when nothing is left. For the first 10 s it
    /// follows `speed_bps`, then the pass's running average, so it stays `Some` through a
    /// later stall: show a stall from `speed_bps == 0`. Always `None` for `"verify"`, which
    /// reads only part of the file.
    pub eta_secs: Option<u64>,
}

/// A typed milestone of an engine operation, for a front-end that drives state
/// (a daemon's job record, a webhook) without parsing log text. Borrowed: an
/// impl copies out what it keeps.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    /// A stage of the operation began: `"open"`, `"mux"`, `"sync"`, `"verify"`, `"copy"`,
    /// `"replace"`, `"extract"`.
    Phase { name: &'static str },
    /// Title `idx` (0-based) starts muxing into `dest` (a sink URL).
    TitleStart { idx: usize, dest: &'a str },
    /// Title `idx` ended: the outcome of a completed mux, or the error it failed with. A
    /// Stop is an error too (`Halted`), never an outcome with `completed = false`.
    TitleDone {
        idx: usize,
        dest: &'a str,
        result: Result<&'a libfreemkv::MuxOutcome, &'a std::io::Error>,
    },
    /// [`crate::run_titles`] or [`crate::run_episodes`] skipped title `idx`: an incidental stub in a
    /// multi-title rip (`empty` when it held no streams, else it could not be decrypted).
    TitleSkipped { idx: usize, empty: bool },
    /// Title `idx` failed, with the error it failed with. [`crate::run_titles`] stops there;
    /// [`crate::run_episodes`] goes on with the rest, except after a Stop or a missing disc key.
    /// From [`crate::mux_image_titles`]: refused its keys before its first title `idx`.
    TitleFailed {
        idx: usize,
        error: &'a std::io::Error,
    },
    /// A written MKV was checked against its title. `runtime_secs` is what the
    /// file showed, `expected_secs` the title's duration.
    Verify {
        path: &'a std::path::Path,
        ok: bool,
        runtime_secs: Option<f64>,
        expected_secs: f64,
    },
    /// A verified file replaced the existing one at `path`.
    Replaced { path: &'a std::path::Path },
    /// A mux's output `dest` opened for `title` as it will be written (libfreemkv's
    /// `Event::OutputOpened`): where a front end prints the pre-mux notes. `file` is the
    /// opened file's identity (device and inode, or volume serial and file index), read from
    /// the mux's own handle; `None` for a non-file sink or when it could not be read.
    OutputOpened {
        dest: &'a str,
        title: &'a libfreemkv::DiscTitle,
        file: Option<(u64, u64)>,
    },
    /// [`crate::run()`] opened and scanned its source: the drive's device path (`None` for
    /// an image or folder) and the disc.
    /// A title run that needs no scan (an explicit title with its keys held, a container)
    /// has none.
    SourceOpened {
        device: Option<&'a str>,
        disc: &'a libfreemkv::Disc,
    },
    /// [`crate::run()`]'s key acquisition ended: the per-source walk, and the ring (`None`
    /// when it refused; the refusal is the run's error).
    Keys {
        trace: &'a libfreemkv::aacs::trace::ResolutionTrace,
        ring: Option<&'a libfreemkv::keys::KeyRing>,
    },
    /// A recovery pass's raw progress (damage, retries), beside the derived
    /// [`Progress`] the engine computes from it.
    Pass(&'a libfreemkv::progress::PassProgress),
    /// A recovery loop milestone: a pass starting or ending, and why the passes ended.
    Recovery(&'a RecoveryEvent<'a>),
}

/// A milestone of the recovery passes ([`Event::Recovery`]), for a front end that narrates
/// them (the server's device log and pass tiles). Pass 1 is the sweep; 2.. are patch passes.
#[derive(Debug)]
#[non_exhaustive]
pub enum RecoveryEvent<'a> {
    /// Pass `pass` starts, with the bytes the earlier passes left.
    PassStart {
        pass: u32,
        good: u64,
        pending: u64,
        unreadable: u64,
    },
    /// Pass `pass` ended: the image's bytes after it, what it recovered (a patch pass), and
    /// whether a transport fault (`wedged`) or a Stop (`halted`) ended it early.
    PassDone {
        pass: u32,
        good: u64,
        unreadable: u64,
        pending: u64,
        recovered: u64,
        wedged: bool,
        halted: bool,
    },
    /// The patch passes start: at most `max`, over `pending` bytes still to retry.
    PatchesStart { max: u32, pending: u64 },
    /// A Stop before pass `pass`: the passes end, the image stays resumable.
    Stopped { pass: u32 },
    /// Before pass `pass` the mapfile could not be read to check convergence; it runs.
    MapUnreadable {
        pass: u32,
        error: &'a std::io::Error,
    },
    /// Before pass `pass` the deliverable's scope was already fully recovered: the passes end.
    Converged { pass: u32 },
    /// Patch pass `pass` failed with `error` under [`crate::OnPatchFailure::Finish`]: the passes
    /// end; the recovery finishes with what was read or, on a dead bus or no disc, wedged.
    PatchFailed {
        pass: u32,
        error: &'a libfreemkv::Error,
    },
    /// Pass `pass` recovered nothing (`recovered == 0`): the passes end.
    NoProgress { pass: u32, recovered: u64 },
    /// The end-of-recovery promotion was applied to `map` (`intact` is false when part of it failed
    /// to record): its Unreadable ranges are the confirmed loss. With no finished patch pass nothing
    /// is promoted, and its damage is still retryable.
    Promoted {
        map: &'a crate::Mapfile,
        intact: bool,
    },
    /// The mapfile could not be read to measure the loss: it is unquantifiable (NaN).
    LossUnmeasured { error: &'a std::io::Error },
}

/// The engine→front-end seam. One trait, implemented once per front-end.
///
/// Every method has a default no-op so a front-end can implement only what it renders. The
/// engine calls these from the rip thread and from its own watcher threads, sometimes at
/// once: keep no per-thread state, and marshal to a UI thread yourself.
pub trait Sink: Send + Sync {
    /// A diagnostic line. Replaces every `eprintln!`/log call the orchestration
    /// used to make directly.
    fn log(&self, _level: Level, _msg: &str) {}

    /// The title a remux is about to mux. No scan calls this: fill a title tree from
    /// `disc.titles`.
    fn title_opened(&self, _title: &libfreemkv::DiscTitle) {}

    /// A progress tick. Called frequently; keep the impl cheap.
    fn progress(&self, _p: &Progress) {}

    /// Reserved: the engine does not call this. Build the result from the value
    /// the entry point returns (e.g. `MultipassResult`), mapped into an `Outcome`
    /// if the front-end wants one.
    fn completed(&self, _outcome: &crate::Outcome) {}

    /// A typed milestone (see [`Event`]). Default ignores it.
    fn event(&self, _e: &Event<'_>) {}

    /// Cooperative cancellation. The engine polls this in every long loop; a
    /// front-end returns `true` to stop the job (Cancel button, Ctrl-C, service
    /// shutdown). Default never cancels.
    fn should_cancel(&self) -> bool {
        false
    }
}

/// A `Sink` that does nothing — for benchmarks, tests, and headless callers
/// that only want the entry point's returned result.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopSink;

impl Sink for NoopSink {}

/// A `Sink` that passes every call on to `inner`, with what one stage of a run adds to it.
pub(crate) struct Tap<'a> {
    pub(crate) inner: &'a dyn Sink,
    /// Sees each event before `inner` does.
    pub(crate) event: Option<&'a (dyn Fn(&Event<'_>) + Sync)>,
    /// Sees each progress tick after `inner` did.
    pub(crate) progress: Option<&'a (dyn Fn(&Progress) + Sync)>,
    /// Answers `should_cancel` (op, extra and the Sink it probes): hands the op token to code
    /// that polls a Sink (the mux watcher, the title loop).
    pub(crate) halt: Option<&'a EngineHalt<'a>>,
}

impl<'a> Tap<'a> {
    /// `inner` with nothing added yet.
    pub(crate) fn over(inner: &'a dyn Sink) -> Self {
        Tap {
            inner,
            event: None,
            progress: None,
            halt: None,
        }
    }
}

impl Sink for Tap<'_> {
    fn log(&self, level: Level, msg: &str) {
        self.inner.log(level, msg)
    }
    fn title_opened(&self, title: &libfreemkv::DiscTitle) {
        self.inner.title_opened(title)
    }
    fn progress(&self, p: &Progress) {
        self.inner.progress(p);
        if let Some(saw) = self.progress {
            saw(p);
        }
    }
    fn completed(&self, outcome: &crate::Outcome) {
        self.inner.completed(outcome)
    }
    fn event(&self, e: &Event<'_>) {
        if let Some(sees) = self.event {
            sees(e);
        }
        self.inner.event(e)
    }
    fn should_cancel(&self) -> bool {
        match self.halt {
            Some(halt) => halt.is_cancelled(),
            None => self.inner.should_cancel(),
        }
    }
}

#[cfg(test)]
#[path = "sink_tests.rs"]
mod tests;
