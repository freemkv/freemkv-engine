//! Producer/consumer plumbing shared by the sweep and patch passes: buffer recycling, bounded
//! send and teardown, and the durable image writes.

use crate::engine_halt::EngineHalt;
use libfreemkv::error::{Error, Result};

#[cfg(test)]
use super::TEARDOWN_ERROR;
use super::mapfile;

/// Bytes the sweep queue holds between the drive and the image writer: about 0.15 s of a BD
/// drive, so a slow fsync or writeback stall does not park the drive. A Stop does not wait
/// for all of it (`sweep::STOP_DRAIN`).
const SWEEP_QUEUE_BYTES: usize = 8 << 20;

/// Longest zero-fill sent as one item: the stall limit sees progress only between items.
pub(super) const FILL_ITEM_BYTES: u64 = 64 << 20;

// Sweep queue depth for batches of `batch_bytes`: about `SWEEP_QUEUE_BYTES`, never below
// libfreemkv's default depth nor above 128 items.
pub(crate) fn sweep_queue_depth(batch_bytes: usize) -> usize {
    let floor = libfreemkv::io::DEFAULT_PIPELINE_DEPTH;
    (SWEEP_QUEUE_BYTES / batch_bytes.max(1)).clamp(floor, 128.max(floor))
}

/// Recycles a pass's batch buffers: the consumer hands each written buffer back and the
/// producer fills it again, so a steady pass allocates nothing per batch. Buffers beyond
/// the pool's capacity are dropped, which bounds the memory it holds.
pub(crate) struct BufPool {
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    size: usize,
}

impl BufPool {
    /// A pool keeping up to `cap` spare buffers of `size` bytes.
    pub(crate) fn new(cap: usize, size: usize) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(cap);
        Self { rx, tx, size }
    }

    /// A `size`-byte buffer, recycled when one is back (its bytes are stale), else new.
    pub(crate) fn take(&self) -> Vec<u8> {
        let mut buf = self.rx.try_recv().unwrap_or_default();
        buf.resize(self.size, 0);
        buf
    }

    /// A buffer holding a copy of `data`, recycled when one is back.
    pub(crate) fn copy_of(&self, data: &[u8]) -> Vec<u8> {
        let mut buf = self.rx.try_recv().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(data);
        buf
    }

    /// The handle a consumer returns written buffers through.
    pub(crate) fn returner(&self) -> BufReturn {
        BufReturn(Some(self.tx.clone()))
    }
}

/// A consumer's way back into a [`BufPool`]; the default returns nothing (buffers drop).
#[derive(Default)]
pub(crate) struct BufReturn(Option<std::sync::mpsc::SyncSender<Vec<u8>>>);

impl BufReturn {
    /// Hand `buf` back for reuse; dropped when the pool is full or gone.
    pub(crate) fn give(&self, buf: Vec<u8>) {
        if let Some(tx) = &self.0 {
            let _ = tx.try_send(buf);
        }
    }
}

// Deadline for ONE producer→consumer handoff (T9): re-armed per send, so already stall-shaped.
// Reuses `JOIN_TIMEOUT_SECS`, since ST-L2 `finish_with_halt`'s 600 s no-progress window (T7).
const SEND_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(libfreemkv::io::pipeline::JOIN_TIMEOUT_SECS);

// Why a send failed: Stop pressed vs. consumer died vs. consumer alive but stalled past
// `SEND_DEADLINE`. `send_with_halt` collapses all three into `Err(item)`
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum SendStall {
    /// The halt token fired while the producer was waiting for a slot. Not an
    /// error: the caller reports the pass as halted and drops the item.
    Halted,
    /// The consumer thread is gone (panicked / receiver dropped), or its `apply`
    /// failed and it now discards every item.
    ConsumerGone,
    /// The consumer is ALIVE but has not taken the item within
    /// [`SEND_DEADLINE`] — the hung-mount case.
    Stalled,
}

impl SendStall {
    /// Numeric library error for the two fatal cases. `Halted` is included for
    /// completeness but callers handle it as an outcome, not an error.
    pub(crate) fn into_error(self) -> Error {
        match self {
            SendStall::Halted => Error::Halted,
            SendStall::ConsumerGone => Error::PipelineConsumerGone,
            // The only TimedOut-kind pipeline variant: "the consumer did not
            // drain within its deadline". `finish_with_halt` returns it for the
            // same condition observed at join instead of at send.
            SendStall::Stalled => Error::PipelineJoinTimeout,
        }
    }

    /// What a failed hand-off makes of the pass: `None` for a Stop (a parked send is a
    /// halt, not a failure), else the error that fails it.
    pub(crate) fn pass_error(self) -> Option<Error> {
        match self {
            SendStall::Halted => None,
            stall => Some(stall.into_error()),
        }
    }
}

// Halt-aware, deadline-bounded replacement for `pipe.send(item)`. Fixes a plain
// `Pipeline::send` blocking forever on a stalled-but-alive consumer.
pub(crate) fn send_bounded<I: Send + 'static, R: Send + 'static>(
    pipe: &libfreemkv::io::pipeline::Pipeline<I, R>,
    item: I,
    halt: &libfreemkv::halt::Halt,
) -> std::result::Result<(), SendStall> {
    send_bounded_within(pipe, item, halt, SEND_DEADLINE)
}

/// [`send_bounded`] with the deadline as a parameter. Exists so the
/// deadline-elapsed branch is testable in milliseconds instead of the ten real
/// minutes [`SEND_DEADLINE`] is (deliberately) set to.
pub(super) fn send_bounded_within<I: Send + 'static, R: Send + 'static>(
    pipe: &libfreemkv::io::pipeline::Pipeline<I, R>,
    item: I,
    halt: &libfreemkv::halt::Halt,
    deadline: std::time::Duration,
) -> std::result::Result<(), SendStall> {
    // A failed consumer drains and discards, so the fast path below would accept every item
    // and the producer read on for a write that already failed.
    if pipe.consumer_failed() {
        return Err(SendStall::ConsumerGone);
    }
    // Try ONCE, without blocking, before halt gets a vote: `send_with_halt` polls halt
    // first and would otherwise discard an item that took real drive time to produce.
    // Nothing here can block; `Disconnected` falls through too so diagnosis stays put.
    let item = match pipe.try_send(item) {
        Ok(()) => return Ok(()),
        Err(e) => e.into_inner(),
    };
    match pipe.send_with_halt(item, halt, deadline) {
        Ok(()) => Ok(()),
        Err(item) => {
            if halt.is_cancelled() {
                return Err(SendStall::Halted);
            }
            if pipe.consumer_failed() {
                return Err(SendStall::ConsumerGone);
            }
            // Not halted: item came back for disconnect/deadline/fatal-apply. One probe
            // separates them; `Ok` stays a success even if apply failed (finish() surfaces
            // the real error). Uses `is_disconnected()`: libfreemkv doesn't re-export the type.
            match pipe.try_send(item) {
                Ok(()) => Ok(()),
                Err(e) if e.is_disconnected() => Err(SendStall::ConsumerGone),
                Err(_) => Err(SendStall::Stalled),
            }
        }
    }
}

// The error that fails a pass whose producer stopped with `producer`, given the consumer's
// teardown result: the producer's, unless the consumer's `apply` had already failed.
pub(crate) fn pass_failure<R>(
    producer: Error,
    consumer: Result<R>,
    consumer_failed: bool,
) -> Error {
    match consumer {
        Err(cause) if consumer_failed => cause,
        _ => producer,
    }
}

// What a pass's teardown tells the run, however the pass ends: that its output stopped taking
// data, and the last saved map's undecryptable units (all, after a clean close). Returns that
// map's counts.
pub(super) fn note_teardown<R>(
    finished: &Result<R>,
    map: &mapfile::MapfileDisown,
    halt: &EngineHalt<'_>,
) -> mapfile::MapStats {
    // Both of one save: an abandoned consumer may still publish another.
    let (stats, blanked) = map.saved();
    if finished.as_ref().is_err_and(crate::multipass::output_hung) {
        halt.mark_output_hung();
    }
    halt.note_blanked(blanked);
    stats
}

// A failed image write/seek: earlier records may cover bytes that never reach disk (a
// latched writeback error surfaces on a LATER write), so the mapfile stops persisting.
fn image_write_failed(map: &mapfile::Mapfile, e: std::io::Error) -> Error {
    map.disown_handle().disown();
    Error::from(e)
}

/// The image a sweep or patch consumer writes: positioned writes plus a durable sync.
/// Production uses [`libfreemkv::io::WritebackFile`]; tests and benches use mocks.
pub(crate) trait ImageFile: std::io::Write + std::io::Seek + Send + 'static {
    /// Make every byte written so far durable (drain, then fsync).
    fn sync_all(&mut self) -> std::io::Result<()>;
}

impl ImageFile for libfreemkv::io::WritebackFile {
    fn sync_all(&mut self) -> std::io::Result<()> {
        libfreemkv::io::WritebackFile::sync_all(self)
    }
}

/// How often a sweep or patch consumer makes the image durable and persists the map. A
/// crash re-reads at most this much drive time; pass end and `close` always persist.
pub(crate) const IMAGE_PERSIST_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

// What a sweep or patch consumer writes: the image and its map.
pub(super) struct ImageOut<F: ImageFile> {
    pub(super) file: F,
    pub(super) map: mapfile::Mapfile,
    /// Whether a failed sync is an error ([`super::output_must_sync`]).
    pub(super) must_sync: bool,
    /// Sync-and-persist cadence ([`IMAGE_PERSIST_INTERVAL`]; tests shorten it).
    pub(super) persist_every: std::time::Duration,
    /// Where a written buffer goes back to the producer for its next read.
    pub(super) recycle: BufReturn,
    /// Blanked units of the next recovered run, counted once its data is written.
    pub(super) blanked_next: u64,
}

impl<F: ImageFile> ImageOut<F> {
    pub(super) fn new(file: F, map: mapfile::Mapfile, must_sync: bool) -> Self {
        Self {
            file,
            map,
            must_sync,
            persist_every: IMAGE_PERSIST_INTERVAL,
            recycle: BufReturn::default(),
            #[cfg(not(test))]
            blanked_next: 0,
            #[cfg(test)]
            blanked_next: super::FIRST_BLANKED.get(),
        }
    }

    pub(super) fn seek(&mut self, pos: u64) -> Result<()> {
        let moved = self.file.seek(std::io::SeekFrom::Start(pos)).map(drop);
        moved.map_err(|e| image_write_failed(&self.map, e))
    }

    pub(super) fn write(&mut self, data: &[u8]) -> Result<()> {
        let written = self.file.write_all(data);
        written.map_err(|e| image_write_failed(&self.map, e))
    }

    // Writes `buf`, read from the disc, at `pos` and records it `Finished`.
    pub(super) fn recovered(&mut self, pos: u64, buf: Vec<u8>) -> Result<()> {
        let len = buf.len() as u64;
        self.seek(pos)?;
        self.write(&buf)?;
        self.recycle.give(buf);
        self.map.add_blanked(std::mem::take(&mut self.blanked_next));
        self.record(pos, len, mapfile::SectorStatus::Finished)
    }

    // Every record goes through here, a fill's included: in memory, until `persist_every` has
    // passed since the last save. Then the image is synced first, so a saved map never marks
    // unsynced bytes Finished. `must_sync: false` (`/dev/null`, a pipe) saves without a sync.
    pub(super) fn record(
        &mut self,
        pos: u64,
        len: u64,
        status: mapfile::SectorStatus,
    ) -> Result<()> {
        self.map.record_unpersisted(pos, len, status)?;
        // Until the sync below, a drop without `close` must not save this record.
        self.map.unsynced |= self.must_sync;
        if self.map.persist_due_after(self.persist_every) {
            if self.must_sync {
                let synced = self.file.sync_all();
                synced.map_err(|e| image_write_failed(&self.map, e))?;
            }
            self.map.flush()?;
        }
        Ok(())
    }

    // The end of `pass`: the image made durable, then the map saved. A failed sync matters only
    // where the output must sync ([`super::output_must_sync`]).
    pub(super) fn finish(&mut self, pass: &str) -> Result<()> {
        if let Err(e) = self.file.sync_all() {
            if self.must_sync {
                tracing::warn!(
                    target: "freemkv::disc",
                    phase = format!("{pass}.sync.failed"),
                    error = %e,
                    os_error = e.raw_os_error(),
                    error_kind = ?e.kind(),
                    "{pass}: sync_all failed"
                );
                return Err(image_write_failed(&self.map, e));
            }
            tracing::warn!(
                target: "freemkv::disc",
                phase = format!("{pass}.sync.skipped"),
                error = %e,
                "{pass}: the output could not be synced; it is no file or block device, so the pass goes on"
            );
        }
        self.map.flush()?;
        Ok(())
    }
}

// Halt-aware teardown, join-side sibling of `send_bounded`: a wedged-but-alive consumer gets a
// grace spin, then is abandoned, instead of blocking `finish` forever.
pub(crate) fn finish_bounded<I: Send + 'static, R: Send + 'static>(
    pipe: libfreemkv::io::pipeline::Pipeline<I, R>,
    halt: &libfreemkv::halt::Halt,
) -> Result<R> {
    #[cfg(test)]
    if let Some(e) = TEARDOWN_ERROR.get() {
        let _ = pipe.finish_with_halt(Some(halt));
        return Err(e());
    }
    // `Some(halt)` even with no Stop bit wired (a never-cancelled default) still arms the
    // join's `JOIN_TIMEOUT_SECS` window: 600 s with no consumer progress, not a total (T7).
    pipe.finish_with_halt(Some(halt))
}

// `finish_bounded` for a sink that owns the `Mapfile`: on failed teardown it DISOWNS it, so an
// abandoned-but-running consumer can't clobber a resumed pass's confirmed progress.
pub(crate) fn finish_bounded_disowning<I: Send + 'static, R: Send + 'static>(
    pipe: libfreemkv::io::pipeline::Pipeline<I, R>,
    halt: &libfreemkv::halt::Halt,
    disown: &mapfile::MapfileDisown,
) -> Result<R> {
    let result = finish_bounded(pipe, halt);
    if let Err(ref e) = result {
        disown.disown();
        tracing::warn!(
            target: "freemkv::disc",
            phase = "finish.mapfile_disowned",
            error = %e,
            "pipeline teardown failed; revoking the consumer's mapfile so an \
             abandoned writer cannot overwrite a later pass's record"
        );
    }
    result
}

// The counts of a pass whose consumer could not save within the grace of a Stop (a slow or hung
// output), else `None`: those of the last map it did save, where a resume starts. They come
// from memory, as reading the file back could hang on the same output.
pub(crate) fn saved_at_stop<R>(
    finished: &Result<R>,
    halt: &libfreemkv::halt::Halt,
    saved: mapfile::MapStats,
) -> Option<mapfile::MapStats> {
    let abandoned = matches!(finished, Err(Error::Halted)) && halt.is_cancelled();
    abandoned.then_some(saved)
}
