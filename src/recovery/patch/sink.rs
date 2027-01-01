//! The patch pipeline's two ends: the items the producer sends, the consumer that writes them
//! and records the mapfile, and the snapshot it publishes.

use std::io::SeekFrom;
use std::sync::{Arc, Mutex};

use libfreemkv::disc::bytes_bad_in_title;
use libfreemkv::error::{Error, Result};
use libfreemkv::io::pipeline::{Flow, Pipeline, Sink};

use super::super::ImageFile;
use super::super::mapfile::{self, MapStats, Mapfile, SectorStatus};
use super::super::section_recover::RecoverySink;

// Bridges [`RecoverySink`] onto the patch consumer pipe: each recovered span
// becomes a [`PatchItem::Recovered`]. A dead / stalled consumer is returned as
// `Err`, which ends the handler chain Fatal instead of reading on.
pub(super) struct PatchRecoverySink<'a> {
    pub(super) pipe: &'a Pipeline<PatchItem, PatchSummary>,
    /// Cancellation token for the send below — the caller's external Stop bit
    /// when there is one (see `recover_section`). Without it this send had no way
    /// to observe a Stop at all: `WRITE_THROUGH_DEPTH` is 1, so a consumer
    /// stalled inside its write parks the producer in `send` indefinitely.
    pub(super) halt: &'a libfreemkv::halt::Halt,
    /// Buffers the consumer handed back, so a span's copy reuses one.
    pub(super) pool: &'a super::super::BufPool,
    /// A Stop dropped an item: what follows is dropped too, or a span could go without its count.
    pub(super) dropped: bool,
}

impl PatchRecoverySink<'_> {
    fn send(&mut self, item: PatchItem) -> Result<()> {
        if self.dropped {
            return Ok(());
        }
        match super::super::send_bounded(self.pipe, item, self.halt) {
            Ok(()) => Ok(()),
            // Ok on halt: not written, the mapfile keeps it bad (only the in-memory
            // set drops it); the chain ends Halted. An Err would fail a Stop.
            Err(super::super::SendStall::Halted) => {
                self.dropped = true;
                Ok(())
            }
            Err(stall) => Err(stall.into_error()),
        }
    }
}

impl RecoverySink for PatchRecoverySink<'_> {
    fn recovered(&mut self, pos: u64, buf: &[u8]) -> Result<()> {
        self.send(PatchItem::Recovered {
            pos,
            buf: self.pool.copy_of(buf),
        })
    }

    fn blanked(&mut self, units: u64) -> Result<()> {
        if units == 0 {
            return Ok(());
        }
        self.send(PatchItem::Blanked { units })
    }
}

/// Item the producer hands to the patch consumer: a recovered span, a range left bad, a count of
/// undecryptable units, or a request to publish.
pub(in crate::recovery) enum PatchItem {
    /// A span one handler read recovered (up to 64 KiB, decrypted on the producer side if
    /// `opts.decrypt` was set). Consumer seeks to `pos`, writes `buf`, records the range as
    /// `Finished`.
    Recovered { pos: u64, buf: Vec<u8> },

    /// The next `Recovered` holds this many units that could not be decrypted.
    Blanked { units: u64 },

    /// Producer marks `[pos, pos+len)` as `NonTrimmed`: a range's residue after its final
    /// tier (tried, still failing). It stays "hopeful" — a later pass retries it; promotion
    /// to true `Unreadable` is the orchestrator's job, applied once after all retry passes.
    NonTrimmed { pos: u64, len: u64 },

    /// Producer is about to report progress: republish the snapshot if it is due, so records
    /// the cadence held back are seen while no new ones arrive.
    Publish,
}

// Mapfile snapshot the sink republishes at most every `REPUBLISH_CADENCE` (always at close), so
// the producer reports progress without the mapfile lock. It may also lag the queued items:
// for display, never for a recovery decision. Derived figures over the DAMAGE set.
pub(in crate::recovery) struct SharedPatchState {
    pub stats: MapStats,
    /// Damage bytes intersecting the main title's extents, over the COMPLETE
    /// damage set. `PassProgress::bytes_bad_in_main_title` verbatim.
    pub bad_bytes_in_title: u64,
    /// The rendered drilldown — located ranges, section count, "+N more" tail,
    /// at-risk movie time — computed over the COMPLETE damage set.
    pub located: libfreemkv::progress::LocatedProgress,
    /// Damage bytes inside the map's own scope (all of it for a map without one). A run with a
    /// narrower scope takes its `skipped` bytes off.
    pub damage_in_scope: u64,
}

impl SharedPatchState {
    /// `title` is the main feature (`patch_titled`'s `main_title`, else title 0); `None` on a disc
    /// with no titles, where there is nothing to locate damage against.
    pub(super) fn from_map(map: &Mapfile, title: Option<&libfreemkv::DiscTitle>) -> Self {
        Self::scoped(map, title, map.scope())
    }

    // `from_map` listing only the damage inside `scope`.
    fn scoped(
        map: &Mapfile,
        title: Option<&libfreemkv::DiscTitle>,
        scope: Option<&[(u64, u64)]>,
    ) -> Self {
        let bad_ranges = map.ranges_with(&mapfile::damage_sector_statuses());
        let (bad_bytes_in_title, located) = title_damage(title, &bad_ranges, scope);
        let damage_in_scope = match map.scope() {
            Some(scope) => mapfile::intersect(&bad_ranges, scope),
            None => bad_ranges,
        }
        .iter()
        .map(|r| r.1)
        .sum();
        Self {
            stats: map.stats(),
            bad_bytes_in_title,
            located,
            damage_in_scope,
        }
    }
}

// Bytes of `bad` in `title`. One with no extents (a failed clip mapping) cannot place them: all
// of them may be its own, up to its size when that is known.
pub(super) fn bad_in_title(title: &libfreemkv::DiscTitle, bad: &[(u64, u64)]) -> u64 {
    if !title.extents.is_empty() {
        return bytes_bad_in_title(title, bad);
    }
    let all = bad.iter().map(|r| r.1).fold(0, u64::saturating_add);
    match title.size_bytes {
        0 => all,
        size => all.min(size),
    }
}

// The damage in `title` and its drilldown. `scope` limits the ranges listed to the pass's own;
// the bytes and time at risk stay the title's, wherever its extents lie.
pub(in crate::recovery) fn title_damage(
    title: Option<&libfreemkv::DiscTitle>,
    bad: &[(u64, u64)],
    scope: Option<&[(u64, u64)]>,
) -> (u64, libfreemkv::progress::LocatedProgress) {
    let Some(t) = title else {
        return Default::default();
    };
    let inside = scope.map(|s| mapfile::intersect(bad, s));
    let listed = inside.as_deref().unwrap_or(bad);
    let bytes = bad_in_title(t, if t.extents.is_empty() { listed } else { bad });
    let mut located = libfreemkv::disc::locate_ranges(listed, t);
    located.main_at_risk_ms = crate::multipass::lost_ms_in_title(t, bytes);
    (bytes, located)
}

// A pass's result from its producer run and consumer teardown: the producer's error wins,
// unless the consumer's `apply` failed first (its write error is the cause).
pub(super) fn settle(
    run_result: Result<()>,
    finish_result: Result<PatchSummary>,
    consumer_failed: bool,
) -> Result<PatchSummary> {
    let Err(e) = run_result else {
        return finish_result;
    };
    // Don't let a close() failure vanish on the both-failed path: it's the only signal
    // that the mapfile on disk is now untrustworthy.
    if let Err(close_err) = &finish_result {
        tracing::warn!(
            target: "freemkv::disc",
            phase = "patch.finish.dropped",
            pass_error = %e,
            close_error = %close_err,
            "patch: consumer close failed while the pass was already failing; the mapfile on disk may be incomplete"
        );
    }
    Err(super::super::pass_failure(
        e,
        finish_result,
        consumer_failed,
    ))
}

// Final summary from [`Sink::close`] on a clean drain: the final mapfile stats. A failed
// sync of an output that must sync ([`super::super::output_must_sync`]) ends `close` with an `Err`
// before this is built, so it never carries a fsync-error field.
pub(in crate::recovery) struct PatchSummary {
    pub stats: MapStats,
}

// Consumer-side of the patch pipeline. Owns the ISO writeback file and the mapfile, and
// publishes the snapshot the producer's progress reports read (see `SharedPatchState`).
pub(in crate::recovery) struct PatchSink<F: ImageFile = libfreemkv::io::WritebackFile> {
    pub(super) file: F,
    pub(super) map: Mapfile,
    /// Whether a failed sync is an error ([`super::super::output_must_sync`]).
    must_sync: bool,
    /// Snapshot the producer reads, at most `REPUBLISH_CADENCE` behind the records applied.
    /// `Mutex` rather than separate atomics because the producer wants stats + drilldown as
    /// a coherent pair.
    pub(super) shared: Arc<Mutex<SharedPatchState>>,
    /// Main feature, so the snapshot's drilldown can be derived here from the
    /// complete damage set rather than from a capped copy on the reader's side.
    /// Cloned once at construction; `patch` never mutates `disc.titles`.
    title: Option<libfreemkv::DiscTitle>,
    /// Last time the shared snapshot was republished. `from_map` walks the
    /// whole damage set every call, so the per-record path throttles to a time
    /// cadence (`REPUBLISH_CADENCE`); the final close always forces a publish.
    last_republish: Option<std::time::Instant>,
    /// Sync-and-persist cadence ([`super::super::IMAGE_PERSIST_INTERVAL`]; tests shorten it).
    pub(super) persist_every: std::time::Duration,
    /// Where a written span's buffer goes back to the producer.
    recycle: super::super::BufReturn,
    /// The map's damage epoch the shared snapshot's drilldown was built at.
    published_epoch: Option<u64>,
    /// Blanked units of the next `Recovered`, counted once its data is written.
    blanked_next: u64,
    /// The scope the drilldown lists: the map's own, or the run's (`list_within`).
    scope: Option<Vec<(u64, u64)>>,
}

/// Minimum interval between per-record snapshot republishes.
const REPUBLISH_CADENCE: std::time::Duration = std::time::Duration::from_millis(250);

impl PatchSink {
    // Opens `path` as a [`libfreemkv::io::WritebackFile`] and pairs it with
    // `map` for the consumer. The producer holds onto the returned
    // `Arc<Mutex<SharedPatchState>>` to poll mapfile state concurrently.
    pub(in crate::recovery) fn new(
        path: &std::path::Path,
        map: Mapfile,
        must_sync: bool,
        title: Option<libfreemkv::DiscTitle>,
    ) -> Result<(Self, Arc<Mutex<SharedPatchState>>)> {
        let file = libfreemkv::io::WritebackFile::open(path).map_err(Error::from)?;
        Ok(PatchSink::over(file, map, must_sync, title))
    }
}

impl<F: ImageFile> PatchSink<F> {
    // A sink writing `file` (the image `new` opens, or a test's in-memory one).
    pub(in crate::recovery) fn over(
        file: F,
        map: Mapfile,
        must_sync: bool,
        title: Option<libfreemkv::DiscTitle>,
    ) -> (Self, Arc<Mutex<SharedPatchState>>) {
        let shared = Arc::new(Mutex::new(SharedPatchState::from_map(&map, title.as_ref())));
        let shared_clone = shared.clone();
        let published_epoch = Some(map.damage_epoch());
        let scope = map.scope().map(<[_]>::to_vec);
        let sink = Self {
            file,
            map,
            must_sync,
            shared,
            title,
            last_republish: None,
            persist_every: super::super::IMAGE_PERSIST_INTERVAL,
            recycle: super::super::BufReturn::default(),
            published_epoch,
            #[cfg(not(test))]
            blanked_next: 0,
            #[cfg(test)]
            blanked_next: super::super::FIRST_BLANKED.get(),
            scope,
        };
        (sink, shared_clone)
    }

    /// List only the damage inside `scope`, the run's own when the map records none.
    pub(in crate::recovery) fn list_within(&mut self, scope: Vec<(u64, u64)>) {
        self.scope = Some(scope);
        self.published_epoch = None;
        self.publish_now();
    }

    /// Return each written span's buffer through `recycle` instead of dropping it.
    pub(in crate::recovery) fn recycle_into(&mut self, recycle: super::super::BufReturn) {
        self.recycle = recycle;
    }

    // Every record goes through here: whichever one persists the map syncs the image first.
    fn record(&mut self, run: (u64, u64, SectorStatus)) -> Result<()> {
        let every = self.persist_every;
        super::super::record_durably(&mut self.file, &mut self.map, self.must_sync, every, run)
    }

    /// Republish the shared snapshot. When `force` is false the update is
    /// throttled to `REPUBLISH_CADENCE`; `force` (used at close) always
    /// publishes the final state.
    pub(super) fn republish(&mut self, force: bool) {
        let now = std::time::Instant::now();
        if !force
            && let Some(prev) = self.last_republish
            && now.duration_since(prev) < REPUBLISH_CADENCE
        {
            return;
        }
        self.last_republish = Some(now);
        self.publish_now();
    }

    pub(super) fn publish_now(&mut self) {
        // Damage unchanged since the last publish: only the stats can have moved.
        let epoch = self.map.damage_epoch();
        if self.published_epoch == Some(epoch) {
            lock_snapshot(&self.shared).stats = self.map.stats();
            return;
        }
        // Build outside the lock (it walks the whole damage set), then swap.
        let next = SharedPatchState::scoped(&self.map, self.title.as_ref(), self.scope.as_deref());
        *lock_snapshot(&self.shared) = next;
        self.published_epoch = Some(epoch);
    }
}

// The snapshot is only ever replaced whole, so a poisoned lock still holds a
// complete (if stale) value: take it rather than cascade the panic.
pub(super) fn lock_snapshot(
    m: &Mutex<SharedPatchState>,
) -> std::sync::MutexGuard<'_, SharedPatchState> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// No `close_stopped` override (the default `close`): this sink renames nothing, and a
// data-less mapfile flush would claim sectors not yet durable. T8: "halted: **Stopped**
// (not a failure)" once the teardown's wait ends; the disowned mapfile keeps the resumable record.
impl<F: ImageFile> Sink<PatchItem> for PatchSink<F> {
    type Output = PatchSummary;

    fn apply(&mut self, item: PatchItem) -> std::result::Result<Flow, Error> {
        // Abandoned by teardown: a resumed pass or the end-of-copy rename owns the image now.
        if self.map.is_disowned() {
            return Ok(Flow::Stop);
        }
        match item {
            PatchItem::Recovered { pos, buf } => {
                let len = buf.len() as u64;
                let lost = |e| super::super::image_write_failed(&self.map, e);
                self.file.seek(SeekFrom::Start(pos)).map_err(lost)?;
                self.file.write_all(&buf).map_err(lost)?;
                self.recycle.give(buf);
                self.map.add_blanked(std::mem::take(&mut self.blanked_next));
                self.record((pos, len, SectorStatus::Finished))?;
            }
            PatchItem::Blanked { units } => self.blanked_next = units,
            PatchItem::NonTrimmed { pos, len } => {
                self.record((pos, len, SectorStatus::NonTrimmed))?;
            }
            PatchItem::Publish => {}
        }
        self.republish(false);
        Ok(Flow::Continue)
    }

    fn close(mut self) -> std::result::Result<Self::Output, Error> {
        // Drain in-flight writeback then fsync; failure matters only where the output must
        // sync ([`super::super::output_must_sync`]).
        if let Err(e) = self.file.sync_all() {
            if self.must_sync {
                tracing::warn!(
                    target: "freemkv::disc",
                    phase = "patch.sync.failed",
                    error = %e,
                    os_error = e.raw_os_error(),
                    error_kind = ?e.kind(),
                    "patch: sync_all failed"
                );
                // The data is not durable: the dropped map must not flush it as Finished.
                self.map.disown_handle().disown();
                return Err(Error::from(e));
            }
            tracing::warn!(
                target: "freemkv::disc",
                phase = "patch.sync.skipped",
                error = %e,
                "patch: the output could not be synced; it is no file or block device, so the pass goes on"
            );
        }
        self.map.flush().map_err(Error::from)?;
        // Final republish so anyone reading the shared snapshot after
        // `Pipeline::finish` sees the post-flush state; the snapshot's
        // contract is that it stays current through close.
        self.republish(true);
        Ok(PatchSummary {
            stats: self.map.stats(),
        })
    }
}
