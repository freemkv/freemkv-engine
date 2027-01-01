//! The sweep producer's consumer-side `Sink<WorkItem>`.
//!
//! A producer/consumer split overlaps the SCSI read, which decrypts as it reads, with
//! file-write + mapfile fsync on the generic [`libfreemkv::io::Pipeline`] +
//! [`libfreemkv::io::Sink`] primitive. This module is the sweep-specific
//! `Sink` impl; the producer-side state machine stays with the producer —
//! `sweep_linked` in `recovery/sweep_pass.rs`.

use std::io::SeekFrom;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use libfreemkv::error::Error;
use libfreemkv::halt::Halt;
use libfreemkv::io::{Flow, Sink};

use super::ImageFile;
use super::mapfile::{MapStats, Mapfile, SectorStatus};

/// Size of the zero buffer a SkipFill is written from ([`SweepSink::zero`]), in bytes.
const ZERO_CHUNK: usize = 64 * 1024;

/// How long the consumer goes on with queued work after a Stop. A normal output takes all of
/// it; a slow one still reaches `close` inside the teardown's grace, and what is left over
/// stays NonTried for the resume.
const STOP_DRAIN: Duration = Duration::from_secs(1);

#[cfg(test)]
thread_local! {
    // (delay of each apply, drain time) for sweeps this thread starts.
    pub(super) static SLOW_CONSUMER: std::cell::Cell<Option<(Duration, Duration)>> =
        const { std::cell::Cell::new(None) };
}

/// Producer → Consumer messages. The consumer applies these in FIFO
/// order; ordering of file writes and mapfile records across items is
/// preserved.
pub(super) enum WorkItem {
    /// Successful batch read. Producer has already decrypted `buf` if
    /// `opts.decrypt` was set. Consumer writes `buf` at `pos` and
    /// records the range as `Finished`.
    Good { pos: u64, buf: Vec<u8> },

    /// The next `Good` holds this many units that could not be decrypted.
    Blanked { units: u64 },

    /// Zero-fill of a failed batch, or of the gap a `JumpAhead` skips. Consumer makes
    /// `[pos, pos+len)` zero (writing zeros unless a fresh image already reads zero there) and
    /// records the range as `NonTrimmed`.
    SkipFill { pos: u64, len: u64 },

    /// Producer wants the latest mapfile stats for the progress
    /// callback. Consumer responds on `prog_tx` with a fresh
    /// [`ProgressSnapshot`]. Best-effort: if the producer hasn't
    /// drained the previous snapshot, the new one is silently
    /// dropped — the producer's local cache stays current enough.
    StatsRequest,
}

/// Snapshot the consumer sends back to the producer for the progress
/// callback.
pub(super) struct ProgressSnapshot {
    pub stats: MapStats,
    /// The damage ranges, or `None` when unchanged since the last snapshot delivered:
    /// the producer then keeps what it derived from the earlier ones.
    pub bad_ranges: Option<Vec<(u64, u64)>>,
}

/// Final summary returned by the consumer thread on shutdown — what
/// `SweepSink::close` produces, surfaced to the producer via
/// `Pipeline::finish`.
pub(super) struct ConsumerSummary {
    pub stats: MapStats,
    /// A Stop left queued work unwritten and unrecorded ([`STOP_DRAIN`]).
    pub cut_short: bool,
}

/// Drain any pending progress snapshots from the consumer. Returns
/// the most recent one, if any, carrying the newest damage ranges among
/// those drained when it has none of its own. The producer caches it
/// for subsequent progress callbacks until a fresh one arrives.
pub(super) fn try_recv_progress(rx: &Receiver<ProgressSnapshot>) -> Option<ProgressSnapshot> {
    let mut latest: Option<ProgressSnapshot> = None;
    while let Ok(mut snap) = rx.try_recv() {
        if snap.bad_ranges.is_none() {
            snap.bad_ranges = latest.and_then(|s| s.bad_ranges);
        }
        latest = Some(snap);
    }
    latest
}

// `Sink<WorkItem>` for sweep. Owns the writeback file + mapfile +
// progress back-channel. `apply` does the file-write + mapfile.record
// per item; `close` drains, fsyncs, and flushes the mapfile.
pub(super) struct SweepSink<F: ImageFile = libfreemkv::io::WritebackFile> {
    file: F,
    map: Mapfile,
    /// Whether a failed sync is an error ([`super::output_must_sync`]).
    must_sync: bool,
    /// Back-channel for `StatsRequest` responses. The producer caches
    /// the latest snapshot and uses it for the progress callback;
    /// dropped sends on a full channel are by design.
    prog_tx: SyncSender<ProgressSnapshot>,
    /// Reusable zero buffer for SkipFill. Held in the sink
    /// so each apply call doesn't reallocate.
    zero: Box<[u8; ZERO_CHUNK]>,
    /// Sync-and-persist cadence ([`super::IMAGE_PERSIST_INTERVAL`]; tests shorten it).
    persist_every: Duration,
    /// Where a written `Good` buffer goes back to the producer for its next read.
    recycle: super::BufReturn,
    /// This pass created the image empty (truncated, then sized), so a byte no write of
    /// this sink reached reads as zero, and a fill over a NonTried range needs no write.
    fresh_image: bool,
    /// The map's damage epoch when damage ranges last reached the producer.
    sent_epoch: Option<u64>,
    /// Blanked units of the next `Good`, counted once its data is written.
    blanked_next: u64,
    /// The pass's stop token, when the consumer first saw it cancelled, how long it then goes
    /// on ([`STOP_DRAIN`]; tests shorten it), and whether it dropped anything after that.
    stop: Halt,
    stop_seen: Option<Instant>,
    stop_drain: Duration,
    cut_short: bool,
    #[cfg(test)]
    apply_delay: Duration,
}

impl<F: ImageFile> SweepSink<F> {
    /// Return each written `Good` buffer through `recycle` instead of dropping it.
    pub(super) fn recycle_into(&mut self, recycle: super::BufReturn) {
        self.recycle = recycle;
    }

    /// Declare the image newly created empty by this pass (truncated and sized, never
    /// written since): fills over still-NonTried ranges then only record.
    pub(super) fn image_is_fresh(&mut self) {
        self.fresh_image = true;
    }

    /// Follow `stop`: once it is cancelled, queued work is taken for [`STOP_DRAIN`] at most.
    pub(super) fn stop_on(&mut self, stop: Halt) {
        self.stop = stop;
    }

    // Whether a Stop is older than the drain time: work still queued is then dropped, neither
    // written nor recorded, so the map never calls it good.
    fn past_stop(&mut self) -> bool {
        if !self.stop.is_cancelled() {
            return false;
        }
        let seen = *self.stop_seen.get_or_insert_with(Instant::now);
        seen.elapsed() >= self.stop_drain
    }

    // Every record goes through here, a fill's included: whichever record persists the map
    // must sync the image first, or earlier Finished records would outrun their data.
    fn record(&mut self, run: (u64, u64, SectorStatus)) -> Result<(), Error> {
        let every = self.persist_every;
        super::record_durably(&mut self.file, &mut self.map, self.must_sync, every, run)
    }

    /// Construct a new `SweepSink` plus the matching progress
    /// receiver. Channel depth on the back-channel is `1` — the
    /// producer's cache is the source of truth between snapshots.
    pub(super) fn new(
        file: F,
        map: Mapfile,
        must_sync: bool,
    ) -> (Self, Receiver<ProgressSnapshot>) {
        let (prog_tx, prog_rx) = sync_channel::<ProgressSnapshot>(1);
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut sink = SweepSink {
            file,
            map,
            must_sync,
            prog_tx,
            zero: Box::new([0u8; ZERO_CHUNK]),
            persist_every: super::IMAGE_PERSIST_INTERVAL,
            recycle: super::BufReturn::default(),
            fresh_image: false,
            sent_epoch: None,
            #[cfg(not(test))]
            blanked_next: 0,
            #[cfg(test)]
            blanked_next: super::FIRST_BLANKED.get(),
            stop: Halt::new(),
            stop_seen: None,
            stop_drain: STOP_DRAIN,
            cut_short: false,
            #[cfg(test)]
            apply_delay: Duration::ZERO,
        };
        #[cfg(test)]
        if let Some((delay, drain)) = SLOW_CONSUMER.with(|c| c.get()) {
            (sink.apply_delay, sink.stop_drain) = (delay, drain);
        }
        (sink, prog_rx)
    }
}

// No `close_stopped` override (the default `close`): this sink renames nothing, and a
// data-less mapfile flush would claim sectors not yet durable. T8: "halted: **Stopped**
// (not a failure)" once the teardown's wait ends; the disowned mapfile keeps the resumable record.
impl<F: ImageFile> Sink<WorkItem> for SweepSink<F> {
    type Output = ConsumerSummary;

    fn apply(&mut self, item: WorkItem) -> Result<Flow, Error> {
        #[cfg(test)]
        std::thread::sleep(self.apply_delay);
        // Abandoned by teardown: a resumed pass owns the image now.
        if self.map.is_disowned() {
            return Ok(Flow::Stop);
        }
        if !matches!(item, WorkItem::StatsRequest) && self.past_stop() {
            self.cut_short = true;
            return Ok(Flow::Continue);
        }
        match item {
            WorkItem::Good { pos, buf } => {
                // Decrypt is on the producer; consumer assumes plaintext.
                let len = buf.len() as u64;
                let lost = |e| super::image_write_failed(&self.map, e);
                self.file.seek(SeekFrom::Start(pos)).map_err(lost)?;
                self.file.write_all(&buf).map_err(lost)?;
                self.recycle.give(buf);
                self.map.add_blanked(std::mem::take(&mut self.blanked_next));
                self.record((pos, len, SectorStatus::Finished))?;
            }
            WorkItem::Blanked { units } => self.blanked_next = units,
            WorkItem::SkipFill { pos, len }
                if self.fresh_image && self.map.is_all(pos, len, SectorStatus::NonTried) =>
            {
                // Already zero: this pass created the image empty and nothing wrote here
                // (every write this sink makes is recorded non-NonTried right after).
                self.record((pos, len, SectorStatus::NonTrimmed))?;
            }
            WorkItem::SkipFill { pos, len } => {
                let map = &self.map;
                self.file
                    .seek(SeekFrom::Start(pos))
                    .map_err(|e| super::image_write_failed(map, e))?;
                // Subsequent writes are sequential; `WritebackFile`'s
                // seek-elision keeps them on the writeback pipeline path.
                let mut filled = 0u64;
                while filled < len {
                    // A fill can run GBs; stop mid-way if teardown abandons us or a Stop is due.
                    if self.map.is_disowned() {
                        return Ok(Flow::Stop);
                    }
                    if self.past_stop() {
                        self.cut_short = true;
                        return Ok(Flow::Continue);
                    }
                    let chunk = (len - filled).min(self.zero.len() as u64) as usize;
                    self.file
                        .write_all(&self.zero[..chunk])
                        .map_err(|e| super::image_write_failed(&self.map, e))?;
                    filled += chunk as u64;
                }
                self.record((pos, len, SectorStatus::NonTrimmed))?;
            }
            WorkItem::StatsRequest => {
                let stats = self.map.stats();
                // DAMAGE only — NOT NonTried (unread remainder ahead of the
                // sweep head): including it made the live drilldown treat the
                // whole unread disc as damage at sweep start, melting to 0.
                let epoch = self.map.damage_epoch();
                let bad_ranges = (self.sent_epoch != Some(epoch)).then(|| {
                    self.map
                        .ranges_with(&crate::recovery::mapfile::damage_sector_statuses())
                });
                let carries = bad_ranges.is_some();
                // Best-effort: drop on backpressure; producer's cache
                // stays current enough.
                let sent = self
                    .prog_tx
                    .try_send(ProgressSnapshot { stats, bad_ranges });
                if sent.is_ok() && carries {
                    self.sent_epoch = Some(epoch);
                }
            }
        }
        Ok(Flow::Continue)
    }

    fn close(mut self) -> Result<Self::Output, Error> {
        // Drain the writeback pipeline + fsync the ISO, then persist
        // any pending mapfile state. Same finalisation order as the
        // pre-Pipeline consumer loop.
        if let Err(e) = self.file.sync_all() {
            if self.must_sync {
                // The data is not durable: the dropped map must not flush it as Finished.
                self.map.disown_handle().disown();
                return Err(Error::from(e));
            }
            tracing::warn!(
                target: "freemkv::disc",
                phase = "sweep.sync.skipped",
                error = %e,
                "sweep: the output could not be synced; it is no file or block device, so the pass goes on"
            );
        }
        self.map.flush()?;

        Ok(ConsumerSummary {
            stats: self.map.stats(),
            cut_short: self.cut_short,
        })
    }
}

#[cfg(test)]
#[path = "sweep_tests.rs"]
mod tests;
