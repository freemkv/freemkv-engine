//! The engine's one cancellation view (stop design v5 §4.2) and the result shape of its
//! `_with` entries (§2.6).
//!
//! [`EngineHalt`] is the op token OR'd with an optional narrower flag (the option structs'
//! `halt` fields, unchanged) and, on the entries that take a Sink (remux, multipass, recovery),
//! its `should_cancel` probe.
//! Every cancellation read in engine production code goes through
//! [`EngineHalt::is_cancelled`]; the patch pass latch is exempt (§4.2).

use crate::sink::Sink;
use libfreemkv::halt::{Halt, WAIT_SLICE};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

// The size libfreemkv counts undecryptable data in: an AACS unit. A smaller piece (a CSS or HD DVD
// pack of one sector) is rounded up to it.
const BLANKED_UNIT_BYTES: u64 = 6144;

/// The op token, an optional narrower flag, and the Sink probe where the entry has one.
///
/// §4.2: "`EngineHalt { op, extra }`, with `is_cancelled() = op || extra`". The op token
/// is always observed, so Stop never depends on `extra` being linked.
pub struct EngineHalt<'a> {
    op: Halt,
    // The caller supplied no op token (a legacy entry): `op` is private and never cancelled.
    op_private: bool,
    extra: Option<Arc<AtomicBool>>,
    // §4.2: "The sink probe is an internal `pub(crate)` field of `EngineHalt`".
    pub(crate) sink: Option<&'a dyn Sink>,
    // A run watcher already mirrors `sink` into `op` or `extra`, so `linked` needs no bridge
    // (a cancel `is_cancelled` sees first is passed on by `cancel_unbridged`).
    sink_watched: bool,
    // A cancel once observed stays observed: a non-sticky `should_cancel` stays a Stop.
    seen: AtomicBool,
    // A pass ended on a transport fault (a one-pass copy reports no `wedged` of its own).
    wedged: AtomicBool,
    // A pass's output stopped taking data: nothing at its path is touched again.
    output_hung: AtomicBool,
    // Damage the last pass left retryable: neither pass result splits it from unread bytes.
    retryable: AtomicU64,
    // Undecryptable units in the image, as last reported.
    blanked: AtomicU64,
    // The image at the output is in the other raw/decrypt mode, and the user was not told yet
    // that it is replaced.
    other_mode: AtomicBool,
}

impl std::fmt::Debug for EngineHalt<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHalt")
            .field("op", &self.op)
            .field("op_private", &self.op_private)
            .field("extra", &self.extra)
            .field("sink", &self.sink.is_some())
            .field("sink_watched", &self.sink_watched)
            .field("seen", &self.seen)
            .field("wedged", &self.wedged)
            .field("output_hung", &self.output_hung)
            .field("retryable", &self.retryable)
            .field("blanked", &self.blanked)
            .field("other_mode", &self.other_mode)
            .finish()
    }
}

impl EngineHalt<'static> {
    /// The view a `_with` entry builds from its `&Halt` and the options' `halt` field.
    pub fn new(op: &Halt, extra: Option<Arc<AtomicBool>>) -> Self {
        Self {
            op: op.clone(),
            op_private: false,
            extra,
            sink: None,
            sink_watched: false,
            seen: AtomicBool::new(false),
            wedged: AtomicBool::new(false),
            output_hung: AtomicBool::new(false),
            retryable: AtomicU64::new(0),
            blanked: AtomicU64::new(0),
            other_mode: AtomicBool::new(false),
        }
    }

    // A legacy entry (no op token): only `extra` can cancel, exactly as before ST-E1.
    pub(crate) fn legacy(extra: Option<Arc<AtomicBool>>) -> Self {
        Self {
            op: Halt::new(),
            op_private: true,
            extra,
            sink: None,
            sink_watched: false,
            seen: AtomicBool::new(false),
            wedged: AtomicBool::new(false),
            output_hung: AtomicBool::new(false),
            retryable: AtomicU64::new(0),
            blanked: AtomicU64::new(0),
            other_mode: AtomicBool::new(false),
        }
    }
}

impl<'a> EngineHalt<'a> {
    // Adds the Sink probe (§4.2: "`op.is_cancelled() || extra || sink.should_cancel()`").
    pub(crate) fn with_sink<'b>(self, sink: &'b dyn Sink) -> EngineHalt<'b>
    where
        'a: 'b,
    {
        EngineHalt {
            op: self.op,
            op_private: self.op_private,
            extra: self.extra,
            sink: Some(sink),
            sink_watched: false,
            seen: self.seen,
            wedged: self.wedged,
            output_hung: self.output_hung,
            retryable: self.retryable,
            blanked: self.blanked,
            other_mode: self.other_mode,
        }
    }

    // `with_sink` for a `sink` whose `should_cancel` a run watcher already mirrors into the
    // op token or `extra`: `is_cancelled` still asks it, but `linked` spawns no bridge for it.
    pub(crate) fn with_watched_sink<'b>(self, sink: &'b dyn Sink) -> EngineHalt<'b>
    where
        'a: 'b,
    {
        EngineHalt {
            sink_watched: true,
            ..self.with_sink(sink)
        }
    }

    /// `op || extra || sink.should_cancel()`, sticky once true.
    pub fn is_cancelled(&self) -> bool {
        if self.seen.load(Ordering::Acquire) {
            return true;
        }
        let now = self.op.is_cancelled()
            || self
                .extra
                .as_ref()
                .is_some_and(|e| e.load(Ordering::Acquire))
            || self.sink.is_some_and(|s| s.should_cancel());
        if now {
            self.seen.store(true, Ordering::Release);
            self.cancel_unbridged();
        }
        now
    }

    // A cancel first seen here may be news to the run watcher of a watched sink, which polls
    // on its own and would miss a `should_cancel` that is true once: cancel the token `linked`
    // handed out without a bridge. A bridge reads `seen` itself.
    fn cancel_unbridged(&self) {
        if !self.sink_watched {
            return;
        }
        match &self.extra {
            None => self.op.cancel(),
            Some(extra) if self.op_private => extra.store(true, Ordering::Release),
            Some(_) => {}
        }
    }

    pub(crate) fn mark_wedged(&self) {
        self.wedged.store(true, Ordering::Release);
    }

    pub(crate) fn wedged(&self) -> bool {
        self.wedged.load(Ordering::Acquire)
    }

    pub(crate) fn mark_output_hung(&self) {
        self.output_hung.store(true, Ordering::Release);
    }

    pub(crate) fn output_hung(&self) -> bool {
        self.output_hung.load(Ordering::Acquire)
    }

    pub(crate) fn note_retryable(&self, bytes: u64) {
        self.retryable.store(bytes, Ordering::Release);
    }

    pub(crate) fn retryable(&self) -> u64 {
        self.retryable.load(Ordering::Acquire)
    }

    // The image's undecryptable units after a pass. Says so to the user, once per run unless more
    // are found.
    pub(crate) fn note_blanked(&self, units: u64) {
        if units <= self.blanked.swap(units, Ordering::AcqRel) {
            return;
        }
        let line = format!(
            "{units} unit(s) of up to 6144 bytes could not be decrypted (no held key opens them, \
             or the data read is damaged) and are not usable in the image: it is kept but not \
             complete; a fresh copy, not another pass, is what can change it"
        );
        tracing::warn!(target: "freemkv::disc", units, "{line}");
        if let Some(sink) = self.sink {
            sink.log(crate::sink::Level::Warn, &line);
        }
    }

    pub(crate) fn blanked(&self) -> u64 {
        self.blanked.load(Ordering::Acquire)
    }

    // `blanked` in bytes: damage to score, though no pass can recover it.
    pub(crate) fn blanked_bytes(&self) -> u64 {
        self.blanked().saturating_mul(BLANKED_UNIT_BYTES)
    }

    pub(crate) fn note_other_mode(&self) {
        self.other_mode.store(true, Ordering::Release);
    }

    // The sweep is replacing the image: if it is in the other mode, tell the user, once.
    pub(crate) fn image_replaced(&self) {
        if self.other_mode.swap(false, Ordering::AcqRel)
            && let Some(sink) = self.sink
        {
            sink.log(
                crate::sink::Level::Warn,
                "multipass_rip: the existing image is in the other raw/decrypt mode; overwriting it",
            );
        }
    }

    /// The caller's op token (a private, never-cancelled one for a legacy entry).
    pub fn op(&self) -> &Halt {
        &self.op
    }

    // Anything but a legacy entry's private token can cancel.
    pub(crate) fn is_wired(&self) -> bool {
        !self.op_private || self.extra.is_some() || self.sink.is_some()
    }

    // Sleeps `d` in `WAIT_SLICE` slices; `true` when a cancel cut it short.
    pub(crate) fn wait(&self, d: Duration) -> bool {
        let start = Instant::now();
        loop {
            if self.is_cancelled() {
                return true;
            }
            let left = d.saturating_sub(start.elapsed());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(WAIT_SLICE));
        }
    }

    // One libfreemkv `Halt` that is cancelled once `self` is: the token itself when it is the
    // only input, else a child a bridge thread cancels within one `WAIT_SLICE`.
    pub(crate) fn linked<R>(&self, f: impl FnOnce(&Halt) -> R) -> R {
        let sink = self.sink.filter(|_| !self.sink_watched);
        match (&self.extra, sink, self.op_private) {
            (None, None, _) => f(&self.op),
            (Some(extra), None, true) => f(&Halt::from_arc(extra.clone())),
            _ => self.bridged(f),
        }
    }

    fn bridged<R>(&self, f: impl FnOnce(&Halt) -> R) -> R {
        let child = Halt::new();
        // Asked once before the work starts, so a cancelled op never races its bridge.
        if self.is_cancelled() {
            child.cancel();
        }
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            let bridge = crate::run::spawn_small(s, "freemkv-halt-bridge", || {
                while !done.load(Ordering::Acquire) {
                    if self.is_cancelled() {
                        child.cancel();
                        return;
                    }
                    std::thread::park_timeout(WAIT_SLICE);
                }
            });
            let _wake = crate::run::WakeOnDrop(bridge.thread().clone());
            let _done = crate::run::SignalDone(&done);
            f(&child)
        })
    }
}

/// How a `_with` entry ended (§2.6): Stop is **Stopped**, never a failure.
#[derive(Debug)]
#[must_use]
pub enum EngineOutcome<T> {
    /// The op ran to its end.
    Done(T),
    /// A cancel ended the op; the partial result, when the op returns one.
    Stopped(Option<T>),
    /// Any error, including every `TimedOut` (§2.6: "`TimedOut` → **Failed** always").
    Failed(libfreemkv::Error),
}

impl<T> EngineOutcome<T> {
    /// Map a `_with` entry's result. `halted` reads an artifact result's own Stop flag.
    ///
    /// §2.6: `Halted` → `Stopped` only on a cancel ([`EngineHalt::is_cancelled`]: the op
    /// token, the narrower flag or the Sink); "Otherwise it … maps to `Failed`". It warns
    /// instead of the spec's `debug_assert!`: a non-sticky `should_cancel` or a source's own
    /// `Halted` reach it.
    pub(crate) fn from_result(
        r: crate::Result<T>,
        halt: &EngineHalt<'_>,
        halted: impl FnOnce(&T) -> bool,
    ) -> Self {
        match r {
            Ok(t) if halted(&t) => EngineOutcome::Stopped(Some(t)),
            Ok(t) => EngineOutcome::Done(t),
            Err(libfreemkv::Error::Halted) if halt.is_cancelled() => EngineOutcome::Stopped(None),
            Err(libfreemkv::Error::Halted) => {
                tracing::warn!(target: "freemkv::disc", "Halted with no cancel: Failed");
                EngineOutcome::Failed(libfreemkv::Error::Halted)
            }
            Err(e) => EngineOutcome::Failed(e),
        }
    }

    /// The result, whichever way the op ended.
    pub fn value(&self) -> Option<&T> {
        match self {
            EngineOutcome::Done(t) | EngineOutcome::Stopped(Some(t)) => Some(t),
            _ => None,
        }
    }

    /// `true` for [`EngineOutcome::Stopped`].
    pub fn is_stopped(&self) -> bool {
        matches!(self, EngineOutcome::Stopped(_))
    }
}

// A Sink whose `should_cancel` is `halt.is_cancelled()` (op, extra and the inner Sink): hands
// the op token to code that polls a Sink (the mux watcher, the title loop).
pub(crate) struct HaltSink<'a> {
    pub(crate) inner: &'a dyn Sink,
    pub(crate) halt: &'a EngineHalt<'a>,
}

impl Sink for HaltSink<'_> {
    fn log(&self, level: crate::sink::Level, msg: &str) {
        self.inner.log(level, msg)
    }
    fn title_opened(&self, title: &libfreemkv::DiscTitle) {
        self.inner.title_opened(title)
    }
    fn progress(&self, p: &crate::sink::Progress) {
        self.inner.progress(p)
    }
    fn completed(&self, outcome: &crate::Outcome) {
        self.inner.completed(outcome)
    }
    fn event(&self, e: &crate::sink::Event<'_>) {
        self.inner.event(e)
    }
    fn should_cancel(&self) -> bool {
        self.halt.is_cancelled()
    }
}

#[cfg(test)]
mod tests;
