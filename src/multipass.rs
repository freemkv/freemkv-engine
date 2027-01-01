//! The multipass rip STRATEGY: sweep → N patch passes → abort-on-loss gate.
//!
//! The loop runs the sweep and patch passes itself (`recovery::sweep_titled`,
//! `patch_titled`) until the disc is clean or progress stalls, then applies the
//! abort-on-loss gate ([`loss_aborts`], hard rule #6): `abort_on_lost_secs == 0`
//! tolerates no damaged byte, a positive value tolerates that many seconds of loss, and
//! an untimeable loss never exceeds it. [`crate::recovery::copy`], ONE dispatch step
//! chosen from mapfile state, serves only the single-pass paths.

use crate::job::Job;
use crate::recovery::mapfile::{MapStats, Mapfile, SectorStatus, intersect, merge_byte_ranges};
use crate::recovery::{CopyOptions, PatchOptions, SweepOptions};
use crate::run::ProgressBridge;
use crate::sink::{Level, RecoveryEvent, Sink};

mod decisions;
mod host;
mod loss;
mod single;
mod titles;

pub(crate) use decisions::pass_should_decrypt;
pub use decisions::{
    PassExit, PassPlan, PatchDecision, end_of_recovery_promotion, measured_scope_bad, pass_exit,
    patch_made_progress, patch_pass_decision, plan_passes, pre_pass_converged, scope_bad_bytes,
    scope_converged,
};
pub(crate) use host::output_hung;
pub use host::{PassHost, ReaderHost};
pub use loss::{
    LossVerdict, abort_lost_bytes, abort_lost_ms, classify_damage, effective_abort_secs,
    loss_aborts, loss_verdict, lost_ms_in_title, should_abort_for_loss, title_bytes_per_sec,
};
#[cfg(test)]
pub(crate) use titles::TITLES_READS;
pub(crate) use titles::{progress_main_title, titles_missing};

use decisions::patch_pass_decision_measured;
use host::{DriveReads, is_drive_fault};
use loss::{
    bad_sector_count, end_of_recovery_bad_sectors, interrupted_lost_ms, recovery_is_complete,
    stopped_severity,
};
use single::single_pass;
use titles::{measured_titles, missing_in, scoped_bad_sectors, titles_lost_ms, titles_scope_bad};

// Names the test module takes from `super::*`.
#[cfg(test)]
use loss::{end_of_recovery_lost_ms, interrupted_severity, loss_is_unscopable, main_title_lost_ms};
#[cfg(test)]
use titles::titles_abort_lost_bytes;

/// Bytes in one optical sector — the unit damage is scored in.
pub(crate) const SECTOR_BYTES: u64 = 2048;

/// The mapfile sector statuses that count as "still bad" (not yet recovered)
/// for the muxable-scope convergence check.
///
/// Defined in [`crate::recovery::mapfile`] alongside the enum it describes;
/// re-exported here because this is the public name front-ends already use.
pub use crate::recovery::mapfile::bad_sector_statuses;

/// The result of a multipass run.
#[derive(Clone, Debug)]
pub struct MultipassResult {
    /// Total bytes the drive could never read. 0 alone is not a perfect rip: see [`Self::complete`].
    pub unreadable_bytes: u64,
    /// Bytes still pending (un-attempted or retryable) when the loop stopped.
    pub pending_bytes: u64,
    /// Good bytes recovered across all passes.
    pub good_bytes: u64,
    /// Playback milliseconds lost in the ripped titles: those [`Job::selection`] resolves to,
    /// summed per title (the default `MainMovie`: the cut the audio filter picks), and only inside
    /// their own extents, even on an ISO rip. A title missing its size or duration is timed at an
    /// estimated rate ([`title_bytes_per_sec`]). NaN when the loss cannot be timed: a damaged
    /// title with no extents (see [`Self::lost_bytes`]), an unreadable damage record, a run that
    /// stopped before the verdict, a single pass (`max_passes` 0) with damage anywhere in what it
    /// covers, or no loss but units that could not be decrypted (their places are not recorded).
    /// Beside other loss those units are not in this figure.
    pub main_lost_ms: f64,
    /// Damaged bytes the loss verdict counted ([`LossVerdict::lost_bytes`]): the whole
    /// disc for an ISO, the ripped titles' otherwise. The loss when `main_lost_ms` is NaN, but
    /// never units that could not be decrypted: those count in [`Self::severity`] and
    /// [`Self::complete`] only.
    /// A run with no verdict (halted, wedged, single pass) counts the whole image's, or a staged
    /// image's scope, and never bytes merely unread.
    pub lost_bytes: u64,
    /// Damage classification from the residual loss.
    pub severity: crate::DamageSeverity,
    /// Number of passes executed (1 sweep + N patch in multipass mode; 1 in
    /// single-pass mode).
    pub passes: u32,
    /// Whether the abort-on-loss gate fired (loss exceeded tolerance after
    /// retries were exhausted).
    pub aborted_for_loss: bool,
    /// Whether the rip was cancelled (halt) mid-pass.
    pub halted: bool,
    /// Whether a TRANSPORT FAULT (a dead bus, or no disc) ended the run, in or before a patch pass.
    ///
    /// Distinct from [`Self::halted`] (the user pressing Stop): its unreached ranges stay
    /// RETRYABLE, so the end-of-recovery promotion does not run. The front-end's cue to
    /// power-cycle the drive and resume from the mapfile. Always false under
    /// [`AfterWedge::Continue`], whose run goes on and ends by its other rules, promotion
    /// included: there [`RecoveryEvent::PassDone`] says which pass a fault ended.
    pub wedged: bool,
    /// True when the image ended with zero unreadable and zero pending bytes (the whole disc,
    /// or a staged image's scope), no ripped title has unread or damaged sectors, even outside
    /// that scope, no unit was left unusable because it could not be decrypted, and the run was
    /// neither halted nor aborted for loss. Such a unit counts wherever it lies in the image,
    /// outside the scope too: the mapfile keeps how many there are, not where.
    /// NOT narrowed to the ripped titles by [`MultipassOpts::is_iso_output`].
    pub complete: bool,
}

/// Options controlling a [`multipass_rip`] run.
#[derive(Clone, Copy, Debug)]
pub struct MultipassOpts {
    /// Patch-retry pass cap, fed into [`plan_passes`]: values above 253 run 253 patch
    /// passes. `0` selects single-pass mode: one sweep-or-resume pass, no sweep/patch
    /// split, no convergence loop, no abort-on-loss gate.
    pub max_passes: u32,
    /// Seconds of playback loss in the ripped titles ([`Job::selection`]) tolerated once
    /// patch retries are exhausted, summed per title: a clip two selected titles share counts
    /// once for each, as each muxed file loses it. `0` aborts on any damaged byte. Units that
    /// could not be decrypted never abort: no pass can recover them.
    /// Forced to `0` when `is_iso_output` regardless of the configured value
    /// (see [`effective_abort_secs`]): an ISO deliverable is a whole-disc
    /// backup and tolerates no damaged byte.
    pub abort_on_lost_secs: u64,
    /// True when the deliverable is a whole-disc ISO image. Scopes both the
    /// per-pass convergence check ([`scope_bad_bytes`]) and the end-of-
    /// recovery abort gate's BYTE count ([`abort_lost_bytes`]) to the whole
    /// disc instead of just the ripped titles' extents, and forces
    /// `abort_on_lost_secs` to `0` via [`effective_abort_secs`].
    ///
    /// It does NOT widen the MILLISECOND figure: [`MultipassResult::main_lost_ms`] stays
    /// scoped to the ripped titles' own extents, summed per title.
    pub is_iso_output: bool,
    /// Sweep attempts allowed: a transport fault the host recovers from
    /// ([`PassHost::recover_transport`]) sweeps again until this many have run.
    /// 0 is treated as 1.
    pub max_sweep_attempts: u32,
    /// Whether the sweep resumes the image's mapfile: `Some` decides (the server's Resume),
    /// `None` resumes a mapfile written in the run's raw/decrypt mode (a single pass also
    /// one that names no mode).
    pub resume_sweep: Option<bool>,
    /// What a failed patch pass does to the run.
    pub on_patch_failure: OnPatchFailure,
    /// What a patch pass that ended on a transport fault does to the run.
    pub after_wedge: AfterWedge,
}

impl Default for MultipassOpts {
    /// Single-pass, no loss tolerance, a title deliverable; the recovery policy of an
    /// engine-only run (one sweep attempt, a failed patch pass fails, a wedge stops).
    fn default() -> Self {
        MultipassOpts {
            max_passes: 0,
            abort_on_lost_secs: 0,
            is_iso_output: false,
            max_sweep_attempts: 1,
            resume_sweep: None,
            on_patch_failure: OnPatchFailure::Fail,
            after_wedge: AfterWedge::Stop,
        }
    }
}

/// What a recovery does when a patch pass fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnPatchFailure {
    /// The run fails with the pass's error.
    Fail,
    /// The passes end and the recovery finishes with what was read (the loss gate, and the
    /// promotion of what a finished patch pass tried); the failure is
    /// [`RecoveryEvent::PatchFailed`]. A dead bus or a missing disc ends the run wedged instead
    /// under [`AfterWedge::Stop`]. A missing key (E7022, E7032), a disc change (UNIT ATTENTION)
    /// or another disc (`disc-mismatch`) still fails the run: none is disc damage.
    Finish,
}

/// What a recovery does after a patch pass ends on a transport fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterWedge {
    /// The recovery ends there, its damage left retryable and unpromoted.
    Stop,
    /// The pass counts like any other: the no-progress rule decides, what is still bad once a patch
    /// pass has finished is promoted, and [`MultipassResult::wedged`] stays false.
    Continue,
}

/// Drive the full multipass STRATEGY LOOP: sweep, then patch passes until the
/// muxable scope is clean, a pass makes no progress, or `opts.max_passes` is
/// reached, then apply the end-of-recovery promotion and the abort-on-loss
/// gate. Damage is measured over the titles `job.selection` picks.
///
/// `opts.max_passes == 0` is a single pass with no retry loop: one `recovery::copy`
/// dispatch, or a fresh sweep when `opts.resume_sweep` is `Some(false)`. Otherwise Pass 1
/// is a `recovery::sweep` (resuming the image's mapfile when one exists), followed by up
/// to `opts.max_passes` `recovery::patch` passes.
pub fn multipass_rip(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    opts: &MultipassOpts,
    sink: &dyn Sink,
) -> crate::Result<MultipassResult> {
    // Every recovery primitive sleeps through damage cooldowns, emitting no
    // progress ticks, so `should_cancel` can't be polled while waiting. Run the
    // whole multipass under one halt token so Stop works mid-cooldown too.
    crate::run::with_cancel_watcher(sink, |halt| {
        let halt = crate::EngineHalt::legacy(Some(halt.clone())).with_watched_sink(sink);
        recover(
            disc,
            &mut ReaderHost(reader),
            iso_path,
            job,
            opts,
            None,
            sink,
            &halt,
        )
    })
}

/// [`multipass_rip`] under the op token `op` (stop design v5 §4.2): every pass and the
/// pass boundaries observe it. A Stop is [`crate::EngineOutcome::Stopped`].
pub fn multipass_rip_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    opts: &MultipassOpts,
    sink: &dyn Sink,
) -> crate::EngineOutcome<MultipassResult> {
    // §4.2: "ST-E1 stops depending on [the watchers], because the op token is observed
    // directly"; the Sink's `should_cancel` stays a cancel input.
    let halt = crate::EngineHalt::new(op, None).with_sink(sink);
    let r = recover(
        disc,
        &mut ReaderHost(reader),
        iso_path,
        job,
        opts,
        None,
        sink,
        &halt,
    );
    crate::EngineOutcome::from_result(r, &halt, |r| r.halted)
}

/// What a staged image for an MKV rip of `titles` must cover: `None` = the whole disc,
/// `Some(ranges)` = only [`libfreemkv::Disc::mkv_staging_ranges`] (nav, UDF and those
/// titles), which holds no bus-encrypted byte even when a stream file is unmapped.
///
/// JUDGEMENT (`keep_image`): a kept staging image must be a real whole-disc image, so
/// it is whole only when kept AND the drive's bus map located every stream file. A
/// scoped image is never a keepable deliverable: the caller discards it after the mux.
pub fn mkv_staging_scope(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    titles: &[usize],
    keep_image: bool,
) -> crate::Result<Option<Vec<(u32, u32)>>> {
    if keep_image && reader.unmapped_stream_files().is_empty() {
        return Ok(None);
    }
    disc.mkv_staging_ranges(reader, titles).map(Some)
}

/// [`multipass_rip`] for an MKV deliverable staged through an image: with `scope`
/// (from [`mkv_staging_scope`]) the sweep and patch passes read only those sectors.
pub fn multipass_rip_staged(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    opts: &MultipassOpts,
    scope: Option<&[(u32, u32)]>,
    sink: &dyn Sink,
) -> crate::Result<MultipassResult> {
    crate::run::with_cancel_watcher(sink, |halt| {
        let halt = crate::EngineHalt::legacy(Some(halt.clone())).with_watched_sink(sink);
        recover(
            disc,
            &mut ReaderHost(reader),
            iso_path,
            job,
            opts,
            scope,
            sink,
            &halt,
        )
    })
}

// The recovery milestone `e`, to the sink.
fn milestone(sink: &dyn Sink, e: RecoveryEvent<'_>) {
    sink.event(&crate::sink::Event::Recovery(&e));
}

// A run that a dead bus or a missing disc ended: its damage stays retryable, so it is not
// promoted, and a resume tries it again.
fn wedged_result(
    sink: &dyn Sink,
    halt: &crate::EngineHalt<'_>,
    passes: u32,
    good_bytes: u64,
    unreadable_bytes: u64,
    pending_bytes: u64,
) -> MultipassResult {
    sink.log(
        Level::Warn,
        "multipass_rip: patch pass ended on a transport fault — \
         the remaining damage is still retryable; power-cycle the \
         drive and resume from the mapfile",
    );
    MultipassResult {
        unreadable_bytes,
        pending_bytes,
        good_bytes,
        main_lost_ms: interrupted_lost_ms(
            unreadable_bytes.saturating_add(halt.blanked_bytes()),
            pending_bytes,
        ),
        lost_bytes: unreadable_bytes + halt.retryable(),
        severity: stopped_severity(halt, unreadable_bytes, pending_bytes),
        passes,
        aborted_for_loss: false,
        halted: false,
        wedged: true,
        complete: false,
    }
}

// What a resumed sweep keeps of `map`, as `sweep_linked` decides it: nothing when it starts over
// (another disc or size, an image gone or cut below MIN_CUT_IMAGE), and of a cut image only what
// it still holds.
fn resumed_progress(
    map: &Mapfile,
    disc: &libfreemkv::Disc,
    iso_path: &std::path::Path,
    job: &Job,
    scope: Option<&[(u64, u64)]>,
) -> MapStats {
    use crate::recovery::{image_state, mapfile::check_mapfile_identity};
    let total = map.total_size();
    let covers = disc
        .image_read_sectors()
        .is_ok_and(|n| u64::from(n) * SECTOR_BYTES == total);
    let Ok(image) = image_state(iso_path, total) else {
        return MapStats::default();
    };
    if !covers || check_mapfile_identity(map, disc, job.keys.as_ref()).is_err() {
        return MapStats::default();
    }
    let kept = image.len / SECTOR_BYTES * SECTOR_BYTES;
    if image.is_short()
        && kept < crate::recovery::MIN_CUT_IMAGE
        && map.stats().bytes_nontried != total
    {
        return MapStats::default();
    }
    // Only a cut image loses anything: what it no longer holds is read again.
    let held = [(
        0,
        if image.is_short() {
            kept.min(total)
        } else {
            total
        },
    )];
    let within = crate::recovery::sweep_scope(map, scope).unwrap_or_else(|| vec![(0, total)]);
    let within = intersect(&within, &[(0, total)]);
    let tried = intersect(&within, &held);
    let len = |ranges: &[(u64, u64)]| ranges.iter().map(|r| r.1).sum::<u64>();
    let of = |status, over: &[(u64, u64)]| len(&intersect(&map.ranges_with(&[status]), over));
    let bytes_unreadable = of(SectorStatus::Unreadable, &tried);
    MapStats {
        bytes_good: of(SectorStatus::Finished, &held),
        bytes_unreadable,
        bytes_pending: len(&within) - of(SectorStatus::Finished, &tried) - bytes_unreadable,
        ..MapStats::default()
    }
}

/// The one recovery implementation behind every `iso://` deliverable (CLI, app, server):
/// a single pass (`max_passes == 0`), or a sweep then up to `max_passes` patch passes, the
/// end-of-recovery promotion and the abort-on-loss gate, with `host`'s hooks between the
/// passes. Damage is measured over the titles `job.selection` picks; `scope` limits the
/// passes to a staged image's sectors.
#[allow(clippy::too_many_arguments)]
pub(crate) fn recover(
    disc: &libfreemkv::Disc,
    host: &mut dyn PassHost,
    iso_path: &std::path::Path,
    job: &Job,
    opts: &MultipassOpts,
    scope: Option<&[(u32, u32)]>,
    sink: &dyn Sink,
    halt: &crate::EngineHalt<'_>,
) -> crate::Result<MultipassResult> {
    let _awake = crate::KeepAwake::acquire();
    let plan = plan_passes(opts.max_passes.min(u8::MAX as u32) as u8);

    // The sweep replaces an image of the other raw/decrypt mode, and says so when it does.
    // A missing or corrupt map starts fresh; an unreadable one (EIO, EACCES) fails the run.
    let mapfile_path = disc.mapfile_for(iso_path);
    let prior = match Mapfile::load(&mapfile_path) {
        Ok(m) => Some(m),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            None
        }
        Err(e) => return Err(libfreemkv::Error::from(e)),
    };
    let map_mode = prior.as_ref().and_then(|m| m.is_raw());
    if map_mode.is_some_and(|r| r != job.raw) {
        halt.note_other_mode();
    }
    let empty_title = libfreemkv::DiscTitle::empty();
    let titles = measured_titles(disc, job, &empty_title);
    let main_title = progress_main_title(disc, job);
    if !plan.multipass {
        // Every pass loads its own copy.
        drop(prior);
        return single_pass(
            disc,
            host.reader(),
            iso_path,
            job,
            opts,
            scope,
            main_title,
            sink,
            halt,
        );
    }

    let scope = scope.map(|s| merge_byte_ranges(&mut crate::recovery::sector_scope_to_bytes(s)));

    // ── Pass 1: the sweep over a mapfile this version wrote (or as the host decides): it
    // refuses another disc's map, sweeps the other raw/decrypt mode fresh, else re-reads
    // NonTried. A recovered transport fault sweeps again, resuming what that attempt wrote. ──
    let resume = opts.resume_sweep.unwrap_or(map_mode.is_some());
    let resumed = match (&prior, resume && map_mode.is_none_or(|raw| raw == job.raw)) {
        (Some(m), true) => resumed_progress(m, disc, iso_path, job, scope.as_deref()),
        _ => MapStats::default(),
    };
    // Every pass loads its own copy.
    drop(prior);
    let mut passes = 0u32;
    let (mut last_good, mut last_unreadable, mut last_pending, mut halted);
    {
        milestone(
            sink,
            RecoveryEvent::PassStart {
                pass: 1,
                good: resumed.bytes_good,
                pending: resumed.bytes_pending,
                unreadable: resumed.bytes_unreadable,
            },
        );
        // A retry resumes what a failed attempt wrote, never a map the fresh sweep was still
        // to replace: that one's file is unchanged.
        let map_file =
            || match std::fs::metadata(&mapfile_path).and_then(|m| Ok((m.modified()?, m.len()))) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                stat => stat.map(Some),
            };
        let before = map_file().map_err(libfreemkv::Error::from)?;
        let mut attempt = 0u32;
        let mut last_err = None;
        // A Stop during a fault of the drive, or while the host recovers it, ends the run as a Stop.
        let failed = |e: libfreemkv::Error| match halt.is_cancelled() {
            true => libfreemkv::Error::Halted,
            false => e,
        };
        let sr = loop {
            attempt += 1;
            if attempt > opts.max_sweep_attempts.max(1) {
                return Err(failed(
                    last_err.unwrap_or(libfreemkv::Error::SourceTerminated),
                ));
            }
            let bridge = ProgressBridge::new(sink);
            // With no map before, whatever is there is the attempt's own. Else a failed stat
            // cannot tell the two apart: the run ends, and the map and image stay.
            let resume = resume
                || (attempt > 1
                    && match map_file() {
                        Ok(now) => now.is_some() && now != before,
                        Err(_) if before.is_none() && !halt.is_cancelled() => true,
                        Err(e) => return Err(failed(libfreemkv::Error::from(e))),
                    });
            let sweep_opts = SweepOptions {
                decrypt: pass_should_decrypt(job.raw),
                resume,
                batch_sectors: None,
                skip_on_error: true,
                progress: Some(&bridge),
                halt: None,
                keys: job.keys.clone(),
            };
            let mut reads = DriveReads {
                inner: host.reader(),
                io_failed: false,
            };
            let swept = crate::recovery::sweep_titled(
                disc,
                &mut reads,
                iso_path,
                &sweep_opts,
                scope.clone(),
                halt,
                main_title,
            );
            let io_failed = reads.io_failed;
            match swept {
                Ok(sr) => break sr,
                Err(e) if is_drive_fault(&e, io_failed) => {
                    if halt.is_cancelled()
                        || halt.output_hung()
                        || !host.recover_transport(attempt, &e)
                    {
                        return Err(failed(e));
                    }
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        };
        passes += 1;
        last_good = sr.bytes_good;
        last_unreadable = sr.bytes_unreadable;
        last_pending = sr.bytes_pending;
        halted = sr.halted;
        milestone(
            sink,
            RecoveryEvent::PassDone {
                pass: 1,
                good: last_good,
                unreadable: last_unreadable,
                pending: last_pending,
                recovered: 0,
                wedged: false,
                halted,
            },
        );
    }

    // ── Pass 2..N: patch passes over the mapfile's bad ranges. ──
    milestone(
        sink,
        RecoveryEvent::PatchesStart {
            max: plan.patch_passes as u32,
            pending: last_pending,
        },
    );
    // The error of a pass whose output hung.
    let mut hung: Option<std::io::Error> = None;
    if halted {
        milestone(sink, RecoveryEvent::Stopped { pass: 2 });
    } else {
        for n in 1..=plan.patch_passes as u32 {
            let pass = n + 1;
            if halt.is_cancelled() {
                milestone(sink, RecoveryEvent::Stopped { pass });
                halted = true;
                break;
            }

            // Loop-top convergence gate: skip remaining passes if the mapfile
            // shows the muxable scope clean. `None` (unreadable/unscopable) never
            // converges; an EMPTY mapfile's `Some(0)` is guarded by `bytes_good`.
            let mux_scope_bad = match Mapfile::load(&mapfile_path) {
                Ok(map) => {
                    let bad = map.ranges_with(&bad_sector_statuses());
                    titles_scope_bad(opts.is_iso_output, &bad, &titles)
                }
                Err(e) => {
                    milestone(sink, RecoveryEvent::MapUnreadable { pass, error: &e });
                    sink.log(
                        Level::Warn,
                        &format!(
                            "multipass_rip: could not read the mapfile to check convergence ({e}) — running the pass"
                        ),
                    );
                    None
                }
            };
            if pre_pass_converged(mux_scope_bad, last_good) {
                milestone(sink, RecoveryEvent::Converged { pass });
                sink.log(
                    Level::Info,
                    "multipass_rip: muxable scope 100% recovered — skipping remaining patch passes",
                );
                break;
            }

            milestone(
                sink,
                RecoveryEvent::PassStart {
                    pass,
                    good: last_good,
                    pending: last_pending,
                    unreadable: last_unreadable,
                },
            );
            host.before_patch(pass);
            let bridge = ProgressBridge::new(sink);
            let patch_opts = PatchOptions {
                keys: job.keys.clone(),
                ..PatchOptions::for_patch_pass(pass_should_decrypt(job.raw), Some(&bridge), None)
            };
            let mut reads = DriveReads {
                inner: host.reader(),
                io_failed: false,
            };
            let patched = crate::recovery::patch_titled(
                disc,
                &mut reads,
                iso_path,
                &patch_opts,
                halt,
                main_title,
                scope.as_deref(),
            );
            let io_failed = reads.io_failed;
            let pr = match patched {
                Ok(pr) => pr,
                // A Stop while the pass was being set up: it read nothing, the image resumes.
                Err(libfreemkv::Error::Halted) if halt.is_cancelled() => {
                    milestone(sink, RecoveryEvent::Stopped { pass });
                    halted = true;
                    break;
                }
                // No bus or no disc as the pass was set up: the drive's fault, not damage.
                Err(e)
                    if opts.on_patch_failure == OnPatchFailure::Finish
                        && opts.after_wedge == AfterWedge::Stop
                        && !halt.is_cancelled()
                        && (is_drive_fault(&e, io_failed)
                            || crate::recovery::medium_absent(&e)) =>
                {
                    milestone(sink, RecoveryEvent::PatchFailed { pass, error: &e });
                    halt.mark_wedged();
                    return Ok(wedged_result(
                        sink,
                        halt,
                        passes,
                        last_good,
                        last_unreadable,
                        last_pending,
                    ));
                }
                Err(e)
                    if opts.on_patch_failure == OnPatchFailure::Finish
                        && !crate::recovery::is_key_stop(&e)
                        && !matches!(
                            e,
                            libfreemkv::Error::MapfileInvalid {
                                kind: "disc-mismatch"
                            }
                        )
                        && !e.scsi_sense().is_some_and(|s| s.is_unit_attention()) =>
                {
                    milestone(sink, RecoveryEvent::PatchFailed { pass, error: &e });
                    if output_hung(&e) || halt.output_hung() {
                        halt.mark_output_hung();
                        hung = Some(e.into());
                    }
                    break;
                }
                Err(e) => return Err(e),
            };
            passes += 1;
            last_good = pr.bytes_good;
            last_unreadable = pr.bytes_unreadable;
            last_pending = pr.bytes_pending;
            let recovered = pr.bytes_recovered_this_pass;
            milestone(
                sink,
                RecoveryEvent::PassDone {
                    pass,
                    good: last_good,
                    unreadable: last_unreadable,
                    pending: last_pending,
                    recovered,
                    wedged: pr.wedged_exit,
                    halted: pr.halted,
                },
            );

            let exit = pass_exit(pr.halted, pr.wedged_exit);
            if exit == PassExit::Cancelled || halt.is_cancelled() {
                halted = true;
                break;
            }
            // A transport fault is NOT an exhausted pass: unreached ranges are
            // still retryable, and falling through would promote them to
            // permanently Unreadable, so a re-run would skip them forever.
            if exit == PassExit::Wedged && opts.after_wedge == AfterWedge::Stop {
                return Ok(wedged_result(
                    sink,
                    halt,
                    passes,
                    last_good,
                    last_unreadable,
                    last_pending,
                ));
            }
            sink.log(
                Level::Info,
                &format!(
                    "multipass_rip: pass {passes} recovered {recovered} bytes; {} bytes still pending",
                    last_pending
                ),
            );
            // Loop-bottom exhaustion gate, evaluated against the SAME pre-pass
            // `mux_scope_bad` the top-of-loop check used: a pass that recovered
            // nothing won't be helped by another pass with the same drive state.
            if patch_pass_decision_measured(mux_scope_bad, Some(recovered))
                == PatchDecision::NoProgress
            {
                milestone(sink, RecoveryEvent::NoProgress { pass, recovered });
                sink.log(
                    Level::Info,
                    "multipass_rip: patch pass made no progress — exhausted, muxing on what we have",
                );
                break;
            }
        }
    }
    // A Stop that landed as the last pass ended still keeps the image resumable.
    halted |= halt.is_cancelled();

    if halted {
        // Severity comes from damage actually recorded — hard-coding Clean here
        // made a cancelled rip with 300 MB unreadable show a "Clean" badge.
        return Ok(MultipassResult {
            unreadable_bytes: last_unreadable,
            pending_bytes: last_pending,
            good_bytes: last_good,
            main_lost_ms: interrupted_lost_ms(
                last_unreadable.saturating_add(halt.blanked_bytes()),
                last_pending,
            ),
            lost_bytes: last_unreadable + halt.retryable(),
            severity: stopped_severity(halt, last_unreadable, last_pending),
            passes,
            aborted_for_loss: false,
            halted: true,
            wedged: false,
            complete: false,
        });
    }

    // ── End-of-recovery promotion + abort-on-loss gate. ──
    let effective_abort = effective_abort_secs(opts.is_iso_output, opts.abort_on_lost_secs);
    // A hung output would hold this thread, and a Stop with it: its map counts as unreadable.
    let loaded = match hung {
        Some(e) => Err(e),
        None => Mapfile::load(&mapfile_path),
    };
    // `verdict` is the engine's one loss verdict; `bad_sectors` is carried out of the match,
    // not derived after: the Ok branch has the mapfile split; the Err branch has only
    // unsplittable counters.
    let (verdict, good_bytes, unreadable_bytes, pending_bytes, bad_sectors, titles_read) =
        match loaded {
            Ok(mut map) => {
                // Only the pass's scope is promoted. The gate below counts every damage
                // status, so what stays retryable never drops out of the loss.
                let mut promotion_intact = true;
                let (promote_from, promote_to) = end_of_recovery_promotion();
                // Only what a finished patch pass tried is confirmed lost: with none (converged
                // after the sweep, or the first one failed) the damage stays retryable.
                let promoted = match crate::recovery::scope_of_pass(&map, scope.as_deref()) {
                    _ if passes < 2 => Ok(()),
                    None => map.promote(promote_from, promote_to),
                    Some(within) => intersect(&map.ranges_with(promote_from), &within)
                        .into_iter()
                        .try_for_each(|(pos, len)| map.record_unpersisted(pos, len, promote_to)),
                };
                if let Err(e) = promoted {
                    promotion_intact = false;
                    sink.log(
                        Level::Warn,
                        &format!("multipass_rip: end-of-recovery promotion failed: {e}"),
                    );
                }
                if let Err(e) = map.flush() {
                    promotion_intact = false;
                    sink.log(
                        Level::Warn,
                        &format!("multipass_rip: failed to flush promoted mapfile: {e}"),
                    );
                }
                milestone(
                    sink,
                    RecoveryEvent::Promoted {
                        map: &map,
                        intact: promotion_intact,
                    },
                );
                let stats = map
                    .stats()
                    .less(&crate::recovery::outside_scope(&map, scope.as_deref()));
                let bad_ranges =
                    map.ranges_with(&crate::recovery::mapfile::damage_sector_statuses());
                let mut verdict =
                    loss_verdict(opts.is_iso_output, &titles, &bad_ranges, effective_abort);
                if !promotion_intact {
                    // Fail-safe: an incomplete damage record cannot vouch for any figure
                    // derived from it, so the rip is not shipped as within tolerance.
                    let (ms, why) = titles_lost_ms(false, &titles, &bad_ranges);
                    if let Some(why) = why {
                        sink.log(Level::Error, why);
                    }
                    verdict.lost_ms = ms;
                    verdict.aborts = true;
                } else if verdict.lost_ms.is_nan() {
                    sink.log(
                        Level::Warn,
                        &format!(
                            "multipass_rip: a ripped title reports no extents, so its loss \
                             cannot be timed — {} bytes unreadable, reported in bytes",
                            verdict.lost_bytes
                        ),
                    );
                    if verdict.aborts && effective_abort > 0 {
                        sink.log(
                            Level::Warn,
                            &format!(
                                "multipass_rip: the loss timed in the other titles already exceeds \
                             {effective_abort} seconds"
                            ),
                        );
                    }
                }
                // A scope narrower than its titles must not hide what they miss.
                let titles_read = missing_in(&map, &titles).max(verdict.lost_bytes) == 0;
                // What the titles miss outside the scope is not in `stats`.
                let bad_sectors = match &scope {
                    Some(asked) => scoped_bad_sectors(
                        &map,
                        asked,
                        &crate::recovery::mapfile::damage_sector_statuses(),
                        &titles,
                        opts.is_iso_output,
                    ),
                    None => end_of_recovery_bad_sectors(&stats),
                };
                (
                    verdict,
                    stats.bytes_good,
                    stats.bytes_unreadable,
                    stats.bytes_pending,
                    bad_sectors,
                    titles_read,
                )
            }
            Err(e) => {
                // Fail-safe: the mapfile — the rip's only damage record — couldn't be read at
                // the abort-decision point, so the rip is not shipped as perfect.
                milestone(sink, RecoveryEvent::LossUnmeasured { error: &e });
                sink.log(
                    Level::Error,
                    &format!(
                        "multipass_rip: mapfile could not be loaded to verify loss — forcing abort ({e})"
                    ),
                );
                // No `MapStats` to split, so the score keeps the whole in-flight aggregate
                // deliberately: this fail-safe path must over-report, not under-report.
                (
                    LossVerdict {
                        lost_bytes: last_unreadable + halt.retryable(),
                        lost_ms: f64::NAN,
                        aborts: true,
                    },
                    last_good,
                    last_unreadable,
                    last_pending,
                    bad_sector_count(last_unreadable, last_pending),
                    false,
                )
            }
        };

    let aborted_for_loss = verdict.aborts;
    // A loss reported in bytes only is scored by its sectors; an aborting NaN (an untrustworthy
    // record, or a loss that cannot be timed) is Serious, even with no sector counted.
    // Undecryptable units are damage to score, though no pass can recover them.
    let bad_sectors = bad_sectors.saturating_add(halt.blanked_bytes() / SECTOR_BYTES);
    let severity = match (verdict.lost_ms.is_nan(), verdict.aborts) {
        (true, true) => crate::DamageSeverity::Serious,
        (true, false) => classify_damage(bad_sectors, 0.0),
        (false, _) => classify_damage(bad_sectors, verdict.lost_ms),
    };
    // Where undecryptable units lie is not recorded: beside them "0 ms lost" is not known.
    let main_lost_ms = if verdict.lost_ms == 0.0 && halt.blanked() > 0 {
        f64::NAN
    } else {
        verdict.lost_ms
    };
    let complete = recovery_is_complete(aborted_for_loss, unreadable_bytes, pending_bytes)
        && titles_read
        && halt.blanked() == 0;

    Ok(MultipassResult {
        unreadable_bytes,
        pending_bytes,
        good_bytes,
        main_lost_ms,
        lost_bytes: verdict.lost_bytes,
        severity,
        passes,
        aborted_for_loss,
        halted: false,
        wedged: false,
        complete,
    })
}

/// One pass of the recovery, for a front end that runs one per invocation (the CLI): a plain
/// copy, or with `multipass` the next step of a resumable recovery — the sweep (skipping past
/// bad sectors), or once it is done a patch pass over what it left — chosen from the image's
/// mapfile. No promotion, no loss gate: the next run carries on.
pub(crate) fn one_pass(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    multipass: bool,
    sink: &dyn Sink,
    (halt, op): (&crate::EngineHalt<'_>, &libfreemkv::Halt),
) -> crate::Result<crate::CopyResult> {
    let bridge = ProgressBridge::new(sink);
    let opts = CopyOptions {
        decrypt: pass_should_decrypt(job.raw),
        multipass,
        progress: Some(&bridge),
        halt: Some(op.as_arc().clone()),
        keys: job.keys.clone(),
    };
    let main_title = progress_main_title(disc, job);
    crate::recovery::copy_titled(disc, reader, iso_path, &opts, halt, main_title)
}

#[cfg(test)]
#[path = "multipass_tests.rs"]
mod tests;
