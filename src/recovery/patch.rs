//! Producer / consumer split for `recovery::patch`.
//!
//! A consumer thread owns the [`libfreemkv::io::WritebackFile`] and the
//! [`super::mapfile::Mapfile`]. The producer thread (`recovery::patch`) keeps
//! the [`libfreemkv::sector::SectorSource`], the wedge streak and decrypt, so the channel carries clean cleartext bytes. It runs over
//! a depth-1 channel ([`libfreemkv::io::pipeline::WRITE_THROUGH_DEPTH`]) so
//! back-pressure kicks in immediately.

#[cfg(test)]
use std::sync::Arc;
use std::sync::Mutex;

use libfreemkv::error::{Error, Result};
#[cfg(test)]
use libfreemkv::io::pipeline::{Flow, Sink};

use super::mapfile;
#[cfg(test)]
use super::mapfile::{MapStats, Mapfile, SectorStatus};
#[cfg(test)]
use super::section_recover::RecoverySink;
use super::section_recover::{
    HandlerCtx, HandlerOutcome, HandlerScoreboard, PatchReader, SECTOR, SPEED_MAX_KBS,
    SectionHandler, run_handlers,
};
use super::{PatchOptions, PatchOutcome};
use crate::engine_halt::EngineHalt;
use libfreemkv::io::pipeline::Pipeline;
use libfreemkv::sector::SectorSource;

mod disc_check;
mod plan_state;
mod sink;
mod tiers;

pub(super) use disc_check::{
    DiscCheck, DiscWitness, WITNESS_LBA, WITNESS_SECTORS, refuse_another_disc,
};
#[cfg(test)]
use disc_check::{FAIL_WITNESS, names_volume};
pub(super) use plan_state::{
    InitialState, PatchLoopState, RegionOutcome, SubRanges, build_outcome, compute_initial_state,
    log_patch_start_snapshot,
};
pub(super) use sink::{PatchItem, PatchSink, PatchSummary, SharedPatchState, title_damage};
use sink::{PatchRecoverySink, bad_in_title, lock_snapshot, settle};
use tiers::{
    build_flat_pool, build_tier_handlers, flat_handler_budget_secs, handler_deadline,
    patch_flat_mode,
};
#[cfg(test)]
use tiers::{
    flat_budget_from_value, flat_budget_override, flat_mode_from_value, flat_mode_override,
};

// Wall-clock budget one handler gets before the chain tries the next idea
// (#55): what's left over becomes NonTrimmed residue instead of hanging.
// Replaces the old 1800 s/range + 3600 s/pass grind budgets.
const PER_HANDLER_BUDGET_SECS: u64 = 60;

/// Minimum interval between progress heartbeats pushed from inside a handler, so
/// the UI's bar/speed move continuously during a long section without flooding
/// the reporter (see the tick closure in `recover_section`).
const PROGRESS_TICK_MS: u64 = 250;

// Breadth-first recovery tiers: 0 fast-sweeps every bad range, 1 deep-recovers
// the residual, 2 runs marginal specialists on the true hardened residual.
// See `PatchCtx::run` and `build_tier_handlers`.
const PATCH_TIERS: usize = 3;

// One recovery read of `[lba, lba+count)` into `buf[..count*2048]`. `recovery` selects the SCSI
// timeout (60 s deep vs fast); `fua` forces the drive to bypass readahead and re-fetch.
pub(super) fn recovery_read<R: SectorSource + ?Sized>(
    reader: &mut R,
    lba: u32,
    count: u16,
    buf: &mut [u8],
    recovery: bool,
    fua: bool,
) -> Result<usize> {
    // AACS unit widening happens inside the whole-disc reader (per-file grid). The
    // caller's buffer is reused, so a short transfer would leave the PREVIOUS span's
    // stale bytes behind: `require_full_read` turns it into a failed read.
    let bytes = count as usize * 2048;
    super::require_full_read(
        reader.read_sectors_fua(lba, count, &mut buf[..bytes], recovery, fua),
        bytes,
        lba,
    )
}

// Per-pass coordination state for one `recovery::patch` run. `state` carries
// ACROSS ranges; per-range scratch is reset at the top of `recover_section`.
struct PatchCtx<'a, 'o> {
    disc: &'a libfreemkv::Disc,
    reader: &'a mut dyn PatchReader,
    pipe: &'a Pipeline<PatchItem, PatchSummary>,
    // Recycled span buffers the consumer returns.
    pool: &'a super::BufPool,
    shared: &'a Mutex<SharedPatchState>,
    opts: &'a PatchOptions<'o>,
    // Index into `disc.titles` of the title progress reports as the main one; `None`: title 0.
    main_title: Option<usize>,
    // The op's cancellation (with `opts.halt`) and the libfreemkv token that follows it.
    halt: &'a EngineHalt<'a>,
    lib: &'a libfreemkv::halt::Halt,
    total_bytes: u64,
    state: PatchLoopState,
    /// Per-pass handler scorecard: grades handlers by recovery rate so the coordinator runs the
    /// winners first and lets duds fall back. Every pass starts with an empty one.
    scoreboard: HandlerScoreboard,
    /// Consecutive wedge-family senses across the WHOLE pass. Seeded into each
    /// per-section `HandlerCtx` and read back after, so a drive fast-fail wedge is
    /// detected even when every bad sub-range is smaller than the abort streak.
    wedge_streak: u32,
    /// The read speed the drive was last set to, carried across ranges; `None` until set.
    drive_speed: Option<u16>,
    /// The image's volume descriptors (see [`DiscWitness`]).
    witness: Option<DiscWitness>,
    /// When the pass last reported; `None` until its first read.
    last_tick: std::cell::Cell<Option<std::time::Instant>>,
}

// Whether a report is due at `now`, at most one each `PROGRESS_TICK_MS` over the whole pass.
fn tick_due(last: &std::cell::Cell<Option<std::time::Instant>>, now: std::time::Instant) -> bool {
    let every = std::time::Duration::from_millis(PROGRESS_TICK_MS);
    let due = last
        .get()
        .is_none_or(|prev| now.duration_since(prev) >= every);
    if due {
        last.set(Some(now));
    }
    due
}

/// The batch label carried through the pass. `block_sectors` no longer sizes any read (the
/// handler chain does); it survives ONLY as this label. `Some(0)` counts as 1, a scrape.
pub(super) fn initial_batch_of(opts: &PatchOptions) -> u16 {
    opts.block_sectors.unwrap_or(1).max(1)
}

// The pass label the front end renders: a single-sector batch is a SCRAPE
// pass, anything larger a TRIM pass; `reverse` decorates whichever it is.
// Shared by `report_patch_progress` so the rule has one implementation.
pub(super) fn pass_kind(initial_batch: u16, reverse: bool) -> libfreemkv::progress::PassKind {
    if initial_batch == 1 {
        libfreemkv::progress::PassKind::Scrape { reverse }
    } else {
        libfreemkv::progress::PassKind::Trim { reverse }
    }
}

// Test-only, thread-local overrides for the two knobs; `set_var`-ing the
// real keys is unsound (see [`flat_mode_from_value`]).
#[cfg(test)]
#[path = "patch_knob_override_tests.rs"]
mod knob_override;

impl PatchCtx<'_, '_> {
    /// Orchestrator (one pass): walk the ordered bad ranges, recovering
    /// each and stopping the whole pass on halt / wedge / transport-fault.
    fn run(&mut self, bad_ranges: &[(u64, u64)]) -> Result<()> {
        let num_ranges = bad_ranges.len();
        // Attack the LARGEST ranges first: big NonTrimmed regions are usually
        // sweep-jump over-marks that read straight back, so tier 0 recovers the
        // bulk of the disc early instead of grinding fragments (ties: low LBA).
        let mut ordered: Vec<(u64, u64)> = bad_ranges.to_vec();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        // Per-range still-bad sets, persisted ACROSS the breadth-first tiers so
        // tier N+1 works on exactly what tier N left behind.
        let mut sections: Vec<SubRanges> = ordered
            .iter()
            .map(|&(p, l)| {
                // The single ingress establishing "all offsets are sector multiples".
                let (p, l) = super::snap_to_sectors(p, l);
                SubRanges::from_section(p, l)
            })
            .collect();

        // Two schedulers pick the handler chain per range: FLAT bandit runs one
        // scorecard-ordered pass over the full pool (best for a hardened, late-
        // resume residual); TIER sweeps easy bulk first, then escalates (fresh rip).
        if patch_flat_mode() {
            for (range_idx, &(range_pos, range_size)) in ordered.iter().enumerate() {
                if sections[range_idx].is_empty() {
                    continue;
                }
                // Single flat pass: this IS the final (only) tier for the range,
                // so surviving residue is recorded NonTrimmed for the next pass.
                let outcome = self.recover_section(
                    0,
                    range_idx,
                    num_ranges,
                    range_pos,
                    range_size,
                    &mut sections[range_idx],
                    /* final_tier */ true,
                    /* flat */ true,
                )?;
                match outcome {
                    RegionOutcome::Completed => {}
                    RegionOutcome::Halted | RegionOutcome::TransportFault => return Ok(()),
                }
            }
            return Ok(());
        }
        for tier in 0..PATCH_TIERS {
            let final_tier = tier + 1 == PATCH_TIERS;
            for (range_idx, &(range_pos, range_size)) in ordered.iter().enumerate() {
                if sections[range_idx].is_empty() {
                    continue; // already fully recovered by an earlier tier
                }
                let outcome = self.recover_section(
                    tier,
                    range_idx,
                    num_ranges,
                    range_pos,
                    range_size,
                    &mut sections[range_idx],
                    final_tier,
                    /* flat */ false,
                )?;
                match outcome {
                    RegionOutcome::Completed => {}
                    RegionOutcome::Halted | RegionOutcome::TransportFault => return Ok(()),
                }
            }
        }
        Ok(())
    }

    /// Run ONE breadth-first tier of the handler chain over one range's
    /// still-bad set. `final_tier` records the surviving residue as
    /// NonTrimmed. Cross-range scheduling lives in [`PatchCtx::run`].
    #[allow(clippy::too_many_arguments)]
    fn recover_section(
        &mut self,
        tier: usize,
        range_idx: usize,
        num_ranges: usize,
        range_pos: u64,
        range_size: u64,
        bad: &mut SubRanges,
        final_tier: bool,
        flat: bool,
    ) -> Result<RegionOutcome> {
        // A Stop before this range's first READ issues none (§5.4 ET5 "before the first READ").
        if self.halt.is_cancelled() {
            self.state.halted = true;
            return Ok(RegionOutcome::Halted);
        }
        tracing::info!(
            target: "freemkv::disc",
            phase = "patch.region.enter",
            tier,
            flat,
            range_index = range_idx,
            num_total_ranges = num_ranges,
            range_lba = range_pos / SECTOR,
            range_size_mb = range_size as f64 / 1_048_576.0,
            bad_bytes = bad.total_len(),
            "entering patch range"
        );

        // Enter at max read speed (handlers pick their own via `ReadParams`, `run_handlers`
        // restores max after each). Programmed only when the drive's speed is unknown or was
        // left lower, not on every range.
        if self.drive_speed != Some(SPEED_MAX_KBS) {
            self.reader.set_speed(SPEED_MAX_KBS);
        }

        // Handler roster. FLAT mode: the whole pool in one chain, best-first by the pass's
        // scorecard. TIER mode: just this tier's roster, ordered the same way. The scorecard
        // starts empty each pass.
        let mut handlers: Vec<Box<dyn SectionHandler>> = if flat {
            build_flat_pool()
        } else {
            build_tier_handlers(tier)
        };

        // Clock seam: handlers read wall time through this so tests can wind a
        // fake clock (the same seam the pass uses for its own timing).
        let now_ptr = self.state.now;
        let now_fn = move || now_ptr();

        // Pass-local cancel latch: the tick's `should_cancel()` answer used to be
        // discarded, so a caller with `opts.halt: None` waited out full per-handler
        // budgets before cancelling. `Arc` so it doubles as a `Halt` when unset.
        let pass_cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Halt token for the sends below: the op's when wired, not the pass latch — a
        // producer parked in `send` can't be reached by the tick-flipped latch.
        let pass_halt = if self.halt.is_wired() {
            self.lib.clone()
        } else {
            libfreemkv::halt::Halt::from_arc(pass_cancel.clone())
        };

        let mut sink = PatchRecoverySink {
            pipe: self.pipe,
            halt: &pass_halt,
            pool: self.pool,
            dropped: false,
        };

        let bad_before = bad.total_len();
        let (outcome, wedge_after, fatal, speed_after) = {
            // Progress heartbeat: a throttled closure pushing a fresh snapshot to the
            // reporter on every read, so the bar/speed move during a handler, not just
            // at section end. Scoped here so its `self.state` borrow ends before below.
            let main_title = super::progress_title(self.disc, self.main_title);
            let opts = self.opts;
            let shared = self.shared;
            let total_bytes = self.total_bytes;
            let state = &self.state;
            // The pass's first read reports at once, so a cancel is seen on read 1.
            let last_tick = &self.last_tick;
            let cancel = &pass_cancel;
            let ext_halt = self.halt;
            let pipe = self.pipe;
            let mut tick = move || {
                // Mirror the op's cancel, and a consumer that can no longer write, on EVERY read,
                // not just on a throttled tick: the pass is over either way.
                if ext_halt.is_cancelled() || pipe.consumer_failed() {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                if tick_due(last_tick, now_ptr()) {
                    // Best effort: a full queue means a record is on its way, which
                    // republishes too.
                    let _ = pipe.try_send(PatchItem::Publish);
                    if report_patch_progress(main_title, state, opts, total_bytes, shared, ext_halt)
                    {
                        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            };
            let mut ctx = HandlerCtx {
                reader: &mut *self.reader,
                sink: &mut sink,
                now: &now_fn,
                // The latch, not `opts.halt` directly: it carries BOTH the
                // external token (mirrored above) and the front-end's
                // `should_cancel()` answer from the progress tick.
                halt: Some(pass_cancel.as_ref()),
                tick: Some(&mut tick),
                unproductive: 0,
                fatal: None,
                // Carry the pass-level wedge streak in so a fast-fail wedge is
                // caught across many small sections, not reset each one.
                wedge_streak: self.wedge_streak,
                // The drive is at max (above); read_span tracks changes.
                cur_speed: SPEED_MAX_KBS,
                witness: self.witness.as_ref(),
            };
            // Per-handler time budget. FLAT is EXPLORE-first: a short slice each, so all 16 get a
            // turn. TIER keeps the full 60 s window. `FREEMKV_PATCH_FLAT_BUDGET` tunes the flat
            // slice only.
            let budget_secs = if flat {
                flat_handler_budget_secs()
            } else {
                PER_HANDLER_BUDGET_SECS
            };
            let o = run_handlers(&mut ctx, &mut handlers, bad, &mut self.scoreboard, |_bad| {
                handler_deadline(now_ptr(), budget_secs)
            });
            (o, ctx.wedge_streak, ctx.fatal.take(), ctx.cur_speed)
        };
        self.wedge_streak = wedge_after;
        self.drive_speed = Some(speed_after);
        // A non-read error (or a sink that can no longer write) ended the chain: fail
        // the pass with it, before any residue is recorded NonTrimmed as damage.
        if let Some(e) = fatal {
            return Err(e);
        }
        // The chain ended because the image can no longer be written; `settle` puts the
        // consumer's own error in place of this one.
        if self.pipe.consumer_failed() {
            return Err(super::SendStall::ConsumerGone.into_error());
        }

        tracing::info!(
            target: "freemkv::disc",
            phase = "patch.region.exit",
            tier,
            range_index = range_idx,
            range_lba = range_pos / SECTOR,
            outcome = ?outcome,
            bad_bytes_before = bad_before,
            bad_bytes_after = bad.total_len(),
            recovered = bad_before.saturating_sub(bad.total_len()),
            "region tier finished"
        );

        // On the FINAL tier, whatever is still bad is this pass's residue: record
        // NonTrimmed and account the range once. A later pass gets another shot;
        // the orchestrator promotes to Unreadable only after the final pass.
        if final_tier {
            for &(pos, len) in bad.ranges() {
                match super::send_bounded(self.pipe, PatchItem::NonTrimmed { pos, len }, &pass_halt)
                {
                    Ok(()) => {}
                    // Same reasoning as the sink above: a Stop that lands
                    // while this residue send is parked ends the pass halted,
                    // not failed.
                    Err(super::SendStall::Halted) => {
                        self.state.halted = true;
                        return Ok(RegionOutcome::Halted);
                    }
                    Err(stall) => return Err(stall.into_error()),
                }
            }
        }

        // A section that ends the pass is always reported; the pass's own last report covers
        // the rest.
        let ends = !matches!(
            outcome,
            HandlerOutcome::Complete | HandlerOutcome::Remaining
        );
        let stop = if ends || tick_due(&self.last_tick, now_ptr()) {
            report_patch_progress(
                super::progress_title(self.disc, self.main_title),
                &self.state,
                self.opts,
                self.total_bytes,
                self.shared,
                self.halt,
            )
        } else {
            self.halt.is_cancelled()
        };
        if stop {
            self.state.halted = true;
            return Ok(RegionOutcome::Halted);
        }

        match outcome {
            // Whether the chain cleared the section or left residue, we always
            // advance to the next range — never hang, never abort mid-pass.
            HandlerOutcome::Complete | HandlerOutcome::Remaining => Ok(RegionOutcome::Completed),
            HandlerOutcome::Halted => {
                self.state.halted = true;
                Ok(RegionOutcome::Halted)
            }
            // Bridge/transport crash: end the pass so the orchestrator can
            // spin-cycle the drive and resume from the mapfile next pass. `Fatal`
            // returned its error above; ending the pass is the safe reading if not.
            HandlerOutcome::TransportFault | HandlerOutcome::Fatal => {
                debug_assert!(
                    outcome != HandlerOutcome::Fatal,
                    "a Fatal chain end must carry its error in ctx.fatal"
                );
                self.state.wedged_exit = true;
                Ok(RegionOutcome::TransportFault)
            }
        }
    }
}

// Build + dispatch a `PassProgress` to the caller's reporter, using the current
// pipeline-shared mapfile snapshot. `true` once `halt` is cancelled at this report
// (outer loop should set `state.halted` and break).
pub(super) fn report_patch_progress(
    main_title: Option<&libfreemkv::DiscTitle>,
    state: &PatchLoopState,
    opts: &PatchOptions,
    total_bytes: u64,
    shared: &Mutex<SharedPatchState>,
    halt: &EngineHalt<'_>,
) -> bool {
    let Some(reporter) = opts.progress else {
        return halt.is_cancelled();
    };
    // Both figures come from the snapshot, derived over the COMPLETE damage set.
    // They used to be computed from a range list capped at 8192 entries, which
    // silently under-reported at-risk bytes on a disc fragmented past that cap.
    let (s, main_title_bad, located, still_bad_work) = {
        let g = lock_snapshot(shared);
        (
            g.stats.less(&state.outside),
            g.bad_bytes_in_title,
            g.located.clone(),
            g.damage_in_scope,
        )
    };
    let kind = pass_kind(state.initial_batch, opts.reverse);
    // Progress = bytes RECOVERED, not a per-range counter: breadth-first tiers bring back
    // readable bulk before any range finishes. `still_bad_work` covers the map's own scope;
    // `skipped` takes out of it the damage this run does not work on.
    let recovered = state
        .work_total
        .saturating_sub(still_bad_work.saturating_sub(state.skipped));
    let pp = libfreemkv::progress::PassProgress {
        kind,
        work_done: recovered,
        work_total: state.work_total,
        bytes_good_total: s.bytes_good,
        bytes_unreadable_total: s.bytes_unreadable,
        bytes_pending_total: s.bytes_pending,
        bytes_retryable_total: s.bytes_retryable,
        bytes_total_disc: total_bytes,
        disc_duration_secs: main_title.map(|t| t.duration_secs),
        bytes_bad_in_main_title: main_title_bad,
        main_title_duration_secs: main_title.map(|t| t.duration_secs),
        main_title_size_bytes: main_title.map(|t| t.size_bytes),
        // The rendered drilldown — located ranges + at-risk movie time —
        // derived by the sink from the in-memory bad-range set + title so the
        // client renders it verbatim and never reads the mapfile.
        located,
    };
    reporter.event(&libfreemkv::Event::Pass(&pp));
    halt.is_cancelled()
}

/// Bytes of a title that are damaged or were never read, from a mapfile.
///
/// Front ends call this after a rip pass to determine
/// how much damage affects a particular title — useful for showing
/// "42s lost (12s in main movie)" in the UI. No map at the path gives 0: nothing was
/// recorded. A map that cannot be read gives the whole title; `u64::MAX` when its size is
/// not known either.
pub fn bytes_bad_in_title_from_mapfile(
    mapfile_path: &std::path::Path,
    title: &libfreemkv::DiscTitle,
) -> u64 {
    let map = match mapfile::Mapfile::load(mapfile_path) {
        Ok(m) => m,
        // A MISSING mapfile is legitimate (no damage tracked): 0 is correct. Any
        // OTHER load error means we CANNOT know the damage, so fail safe by
        // reporting the ENTIRE title as bad rather than returning 0 ("clean").
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            tracing::warn!(
                target: "freemkv::disc",
                path = %mapfile_path.display(),
                error = %e,
                "bytes_bad_in_title: mapfile load failed; reporting whole title bad (fail-safe: cannot confirm clean)"
            );
            return bad_in_title(title, &[(0, u64::MAX)]);
        }
    };
    // The CONVERGENCE set (includes NonTried), not the damage set: a
    // front-end asking "how much of the main title is still bad" must count
    // the unread remainder too, or an interrupted rip reports as clean.
    let mut bad_ranges = map.ranges_with(&mapfile::bad_sector_statuses());
    // A title that cannot place the damage is not charged with what lies outside the scope.
    if title.extents.is_empty()
        && let Some(scope) = map.scope()
    {
        bad_ranges = mapfile::intersect(&bad_ranges, scope);
    }
    bad_in_title(title, &bad_ranges)
}

/// [`patch()`] under the op token `op` (stop design v5 §4.2), OR'd with `opts.halt`; the
/// pass latch stays exempt. A Stop is [`crate::EngineOutcome::Stopped`].
pub fn patch_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &PatchOptions,
) -> crate::EngineOutcome<PatchOutcome> {
    let halt = crate::EngineHalt::new(op, opts.halt.clone());
    let r = patch_in(disc, reader, path, opts, &halt);
    crate::EngineOutcome::from_result(r, &halt, |r| r.halted)
}

/// Pass 2..N of a multipass rip: re-read the bad ranges recorded in the
/// sidecar mapfile and try to recover them.
///
/// The walk is LARGEST-RANGE-FIRST (ties: lowest LBA first), not
/// positional: the big `NonTrimmed` regions are usually sweep skip-ahead
/// overshoot that reads straight back, so taking them first recovers the
/// bulk of the disc in the first minutes. Returns a [`PatchOutcome`] with
/// recovered byte counts and wedge-detection signals. Paired with
/// [`super::sweep()`]; caller drives the retry loop and pass dispatch.
pub fn patch(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &PatchOptions,
) -> Result<PatchOutcome> {
    patch_in(
        disc,
        reader,
        path,
        opts,
        &EngineHalt::legacy(opts.halt.clone()),
    )
}

// A patch pass under `halt`, which already holds `opts.halt`.
pub(crate) fn patch_in(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &PatchOptions,
    halt: &EngineHalt<'_>,
) -> Result<PatchOutcome> {
    patch_titled(disc, reader, path, opts, halt, None, None)
}

// `patch_in` reporting `main_title` (an index into `disc.titles`; `None`: title 0) as the
// main title in its progress.
// `scope` limits it to a staging's sectors when the map records none (see `scope_of_pass`).
pub(crate) fn patch_titled(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &PatchOptions,
    halt: &EngineHalt<'_>,
    main_title: Option<usize>,
    scope: Option<&[(u64, u64)]>,
) -> Result<PatchOutcome> {
    let _awake = crate::KeepAwake::acquire();
    halt.linked(|lib| patch_linked(disc, reader, path, opts, halt, lib, main_title, scope))
}

// `patch_in` with `lib`, the libfreemkv token that follows `halt`.
#[allow(clippy::too_many_arguments)]
fn patch_linked(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &PatchOptions,
    halt: &EngineHalt<'_>,
    lib: &libfreemkv::halt::Halt,
    main_title: Option<usize>,
    scope: Option<&[(u64, u64)]>,
) -> Result<PatchOutcome> {
    use libfreemkv::io::pipeline::{Pipeline, WRITE_THROUGH_DEPTH};

    // Pre-flight decrypt gate (also enforced in `copy`; re-checked here so a
    // direct `patch` caller can't bypass it): a decrypting pass with no usable
    // key would write ciphertext into recovered ranges. No-op for `--raw`.
    crate::resolve::ensure_decryptable_with(disc, !opts.decrypt, opts.keys.as_ref())?;

    let patch_t0 = std::time::Instant::now();
    let mapfile_path = disc.mapfile_for(path);
    // An interrupted rename is settled before this pass reads around it.
    let skip = super::names::settle_before_pass(path);
    let InitialState {
        map,
        stats: initial_stats,
        total_bytes,
        bad_ranges,
        damage_total,
        is_regular,
    } = compute_initial_state(path, &mapfile_path)?;
    let pass_scope = super::scope_of_pass(&map, scope);
    let outside = super::outside_scope(&map, scope);
    let mut bad_ranges = match &pass_scope {
        Some(scope) => mapfile::intersect(&bad_ranges, scope),
        None => bad_ranges,
    };
    if !skip.is_empty() {
        bad_ranges = mapfile::subtract(&bad_ranges, &skip);
    }
    let work_total: u64 = bad_ranges.iter().map(|r| r.1).sum();
    let skipped = damage_total - work_total;
    // AACS BD Pre-recorded 0.953 §3.7 Note: "PC Host shall decrypt bus-encrypted Clip AV
    // stream file". A scoped (MKV-staging) pass only re-reads its scope, where none is lost.
    if pass_scope.is_none() {
        libfreemkv::sector::bus_removal::ensure_image_debussable(reader)?;
    }
    // Same reasoning as the decrypt gate: `copy`/`sweep` verify the mapfile
    // describes THIS disc, and `patch` must not skip that — otherwise a leftover
    // mapfile from disc B patches its ranges into disc A's ISO as "Finished".
    mapfile::check_mapfile_identity(&map, disc, opts.keys.as_ref()).map_err(Error::from)?;
    // `copy` and `sweep` overwrite an image of the other mode; `patch` cannot, and one image
    // must not hold both. On a disc with no cipher the two modes write the same bytes.
    let ciphered = disc.encrypted || disc.aacs.is_some() || disc.css.is_some();
    if ciphered && map.is_raw().is_some_and(|raw| raw == opts.decrypt) {
        tracing::warn!(
            target: "freemkv::scan",
            phase = "patch",
            "refusing: the image is in the other raw/decrypt mode"
        );
        return Err(Error::MapfileInvalid { kind: "mode" });
    }
    if mapfile::abandoned_writer_alive(&mapfile_path) {
        tracing::warn!(
            target: "freemkv::disc",
            phase = "late_writer",
            "an abandoned writer still holds this image; a late write from it could overwrite recovered data"
        );
    }
    // COVERAGE. `total_bytes` (the denominator every reported figure derives
    // from) comes wholly from the untrusted mapfile, never checked against the
    // drive. `copy` forces a fresh sweep on mismatch; `patch` refuses instead.
    if total_bytes != disc.capacity_bytes {
        tracing::info!(
            target: "freemkv::scan",
            phase = "patch",
            mapfile_total = total_bytes,
            disc_capacity = disc.capacity_bytes,
            "refusing: the mapfile does not cover the disc in the drive"
        );
        return Err(Error::MapfileInvalid { kind: "coverage" });
    }
    // Same argument as the identity gate: patch never re-reads what the mapfile
    // calls Finished, so a since-truncated image reports success over data past
    // the cut. `copy`/`sweep` force a fresh sweep on this; `patch` refuses.
    let image = crate::recovery::image_state(path, total_bytes)?;
    if is_regular && image.is_short() {
        tracing::info!(
            target: "freemkv::scan",
            phase = "patch",
            have = image.len,
            want = image.want,
            "refusing: the image is shorter than the mapfile describes"
        );
        return Err(Error::ImageTruncated {
            have: image.len,
            want: image.want,
        });
    }
    tracing::info!(
        target: "freemkv::scan",
        phase = "patch",
        num_ranges = bad_ranges.len(),
        reverse = opts.reverse,
        "begin"
    );
    let bytes_good_before = initial_stats.bytes_good;
    lib.check()?;

    // As in sweep: AACS reads widen to file unit grids, raw copies retain ciphertext, names
    // stay as read. An empty work list reads nothing but a long image's disc check: skip its
    // setup reads, retaining normal sink/settle and physical-read failure behavior.
    let mut reader = super::whole_disc::whole_disc_decrypting_reader(
        disc,
        reader,
        opts.decrypt && !bad_ranges.is_empty(),
        false,
        halt.is_wired().then_some(lib),
        opts.keys.as_ref(),
    )
    .map_err(|e| super::setup_fault(e, halt))?;
    let reader = &mut reader;
    // A long image is cut only after the disc was compared with it, with nothing to patch too.
    if !bad_ranges.is_empty() || image.len > image.want {
        let check = refuse_another_disc(path, &map, reader, halt, false)?;
        super::cut_if_checked(path, &image, check == DiscCheck::Same)?;
    }
    // Logged from the live map before it moves into the sink (no entry copy).
    log_patch_start_snapshot(map.entries(), &initial_stats, bytes_good_before);

    let witness = match DiscWitness::of_image(path, &map) {
        Ok(witness) => witness,
        Err(_) => Some(DiscWitness::unread()),
    };
    // Spawn the consumer: `WritebackFile`/`Mapfile` move into the sink; the shared
    // snapshot lets producer callbacks read consumer effects. Disown taken
    // BEFORE the move so abandoned teardown can still stop a stale mapfile write.
    let map_disown = map.disown_handle();
    let (mut sink, shared) = PatchSink::new(
        path,
        map,
        super::output_must_sync(std::fs::metadata(path)),
        super::progress_title(disc, main_title).cloned(),
    )?;
    // Spans are at most one handler read (64 KiB); a few spares cover the depth-1 queue.
    let pool = super::BufPool::new(WRITE_THROUGH_DEPTH + 2, 0);
    sink.recycle_into(pool.returner());
    if let Some(s) = &pass_scope {
        sink.list_within(s.clone());
    }
    // A shallow queue bounds the recovered data not yet written: the producer is at most two
    // spans ahead, one being applied and one queued. No recovery decision reads the snapshot.
    let pipe = Pipeline::<PatchItem, _>::spawn(WRITE_THROUGH_DEPTH, sink)?;
    // Halt token for the teardown below: the op's, as `recover_section`'s `pass_halt`; with none
    // wired, a never-cancelled token leaves the join's no-progress window as its only bound (T7).
    let finish_halt = lib.clone();

    // Log ISO file size at patch start for write monitoring
    if let Ok(metadata) = std::fs::metadata(path) {
        tracing::info!(
            target: "freemkv::disc",
            phase = "patch.iso_size.start",
            iso_bytes = metadata.len(),
            "ISO file size at patch start"
        );
    }

    // The handler chain sizes the reads. `block_sectors` (at least 1) and `reverse` only pick the
    // reported PassKind; `full_recovery` is only logged.
    let initial_batch = initial_batch_of(opts);
    let recovery = opts.full_recovery;

    tracing::info!(
        target: "freemkv::disc",
        phase = "patch.ranges",
        num_ranges = bad_ranges.len(),
        work_total,
        reverse_mode = opts.reverse,
        "Bad ranges for patch"
    );
    tracing::info!(
        target: "freemkv::disc",
        phase = "patch.start",
        block_sectors = initial_batch,
        recovery,
        reverse = opts.reverse,
        wedged_threshold = opts.wedged_threshold,
        num_ranges = bad_ranges.len(),
        work_total,
        bytes_good_start = bytes_good_before,
        "patch entered"
    );

    // Drive the recovery: build the per-pass context, then walk the ordered bad
    // ranges. `run` owns the tier / range walk and the pass-ending conditions;
    // `recover_section` runs one tier's handler chain over one range.
    let mut ctx = PatchCtx {
        disc,
        reader,
        pipe: &pipe,
        pool: &pool,
        shared: &shared,
        opts,
        main_title,
        halt,
        lib,
        total_bytes,
        state: PatchLoopState {
            skipped,
            outside,
            ..PatchLoopState::new(bytes_good_before, initial_batch, work_total)
        },
        scoreboard: HandlerScoreboard::default(),
        wedge_streak: 0,
        drive_speed: None,
        witness,
        last_tick: std::cell::Cell::new(None),
    };
    // Hold the pass result rather than `?`-ing it: the teardown below runs
    // `PatchSink::close` (sync_all + mapfile.flush), and returning early here
    // skipped it, leaving the on-disk damage record unflushed on error paths.
    let run_result = ctx.run(&bad_ranges);
    ctx.scoreboard.log();
    let PatchCtx { mut state, .. } = ctx;

    // Drain the consumer unconditionally: drop tx, wait for `close`, take final
    // stats. Bounded by the SAME Stop bit `recover_section`'s sends use — a plain
    // `Pipeline::finish` once hung joining a wedged consumer and swallowed a halt.
    let consumer_failed = pipe.consumer_failed();
    let mut finish_result = super::finish_bounded_disowning(pipe, &finish_halt, &map_disown);
    let saved = super::note_teardown(&finish_result, &map_disown, halt);
    if let Some(stats) = super::saved_at_stop(&finish_result, &finish_halt, saved) {
        finish_result = Ok(PatchSummary { stats });
        state.halted = true;
    }
    let summary = settle(run_result, finish_result, consumer_failed)?;
    halt.note_retryable(summary.stats.less(&state.outside).bytes_retryable);
    // `close` published the final state: end the pass's bar on it.
    if work_total > 0 && !state.halted && !state.wedged_exit {
        let title = super::progress_title(disc, main_title);
        let _ = report_patch_progress(title, &state, opts, total_bytes, &shared, halt);
    }

    let outcome = build_outcome(
        &state,
        &summary,
        path,
        total_bytes,
        bad_ranges.len(),
        opts.wedged_threshold,
    );
    if outcome.wedged_exit {
        halt.mark_wedged();
    }
    tracing::info!(
        target: "freemkv::scan",
        phase = "patch",
        recovered = outcome.bytes_recovered_this_pass,
        halted = outcome.halted,
        wedged_exit = outcome.wedged_exit,
        elapsed_ms = patch_t0.elapsed().as_millis() as u64,
        "end"
    );
    Ok(outcome)
}

#[cfg(test)]
#[path = "patch_tests.rs"]
mod tests;

// The live progress drilldown is built from `SharedPatchState` over the COMPLETE
// damage set; the totals `report_patch_progress` derives must not shrink when a
// disc fragments past libfreemkv's display cap (or the old 8192-entry one).
#[cfg(test)]
#[path = "patch_truncated_range_reporting_tests.rs"]
mod truncated_range_reporting_tests;

// `bytes_bad_in_title_from_mapfile` feeds the CLI's damage report; nothing
// constrained it before (a mutation run replaced the body with `0` and the
// suite stayed green). Each of its three documented answers gets a test.
#[cfg(test)]
#[path = "patch_bytes_bad_from_mapfile_tests.rs"]
mod bytes_bad_from_mapfile_tests;

#[cfg(test)]
#[path = "patch_snap_tests.rs"]
mod snap_tests;
