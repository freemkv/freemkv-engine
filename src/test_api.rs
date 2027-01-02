//! The recovery steps and decision rules [`crate::run_with`] is made of, one at a time, for tests
//! here and in the front ends. Only with the feature `test-util`, which no release build turns on.

pub use crate::engine_halt::EngineOutcome;
pub use crate::multipass::{abort_lost_bytes, loss_aborts, should_abort_for_loss};
pub use crate::mux::{TitleAction, decide_title};
pub use crate::recovery::{CopyOptions, PatchOptions, PatchOutcome, SweepOptions};
pub use crate::remux::remux_iso_with;

use crate::engine_halt::EngineHalt;
use crate::multipass::{ReaderHost, recover};
use crate::recovery::{copy_titled, patch_titled, sector_scope_to_bytes, sweep_titled};
use crate::{CopyResult, Job, MultipassOpts, MultipassResult, Result, Sink};
use libfreemkv::SectorSource;
use std::path::Path;

/// Copy `disc` to the image at `path`, one pass a call, as its mapfile says: with none (or a
/// damaged one, or one of another size) the disc is read from the start and an image already
/// there is replaced; otherwise the unread sectors are read. With `opts.multipass` and nothing
/// left unread, the pass is a [`patch()`] of the damaged sectors. An image with nothing left to
/// do is kept; bytes past the disc's end are cut once the image was shown to be of the disc in
/// the drive. One of the other raw/decrypt mode is overwritten; one known to be another disc's
/// is refused (E6011). [`copy_with`] takes a stop token.
pub fn copy(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &CopyOptions,
) -> Result<CopyResult> {
    let halt = EngineHalt::legacy(opts.halt.clone());
    copy_titled(disc, reader, path, opts, &halt, None)
}

/// [`copy()`] under the op token `op` (stop design v5 §4.2): the token is observed at every
/// read, pause and hand-off, OR'd with `opts.halt`. A Stop is [`EngineOutcome::Stopped`].
pub fn copy_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &CopyOptions,
) -> EngineOutcome<CopyResult> {
    let halt = EngineHalt::new(op, opts.halt.clone());
    let r = copy_titled(disc, reader, path, opts, &halt, None);
    EngineOutcome::from_result(r, &halt, |r| r.halted)
}

/// Pass 1 of a multipass rip: walk the disc forward, write every readable
/// sector into `path`, and record the result in the sidecar mapfile. With
/// `skip_on_error: true`, a bad sector zero-fills + marks `NonTrimmed` and
/// the sweep keeps going (jumping ahead through dense damage); without it,
/// the first read failure aborts.
///
/// One pass only: [`copy()`] picks between this and [`patch()`] from the mapfile, and
/// [`multipass_rip`] runs the whole sweep-and-patch loop.
/// A resume over a scoped (MKV-staging) mapfile widens it to the whole disc.
pub fn sweep(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &SweepOptions,
) -> Result<CopyResult> {
    let halt = EngineHalt::legacy(opts.halt.clone());
    sweep_titled(disc, reader, path, opts, None, &halt, None)
}

/// [`sweep()`] under the op token `op`, as [`copy_with`].
pub fn sweep_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &SweepOptions,
) -> EngineOutcome<CopyResult> {
    let halt = EngineHalt::new(op, opts.halt.clone());
    let r = sweep_titled(disc, reader, path, opts, None, &halt, None);
    EngineOutcome::from_result(r, &halt, |r| r.halted)
}

/// [`sweep()`] over only `scope` (`(lba, sectors)`, e.g. from
/// [`libfreemkv::Disc::mkv_staging_ranges`]): a staged image for an MKV rip. The
/// mapfile records the scope, so the file is never taken for a whole-disc image.
///
/// No bus-map gate: every sector in such a scope is either BEF=0 (AACS BD Pre-recorded
/// 0.953 §3.7: "the BEF shall be set to 0b for the sectors that do not correspond to
/// Clip AV stream files") or a title extent the drive de-busses.
pub fn sweep_scoped(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &SweepOptions,
    scope: &[(u32, u32)],
) -> Result<CopyResult> {
    let halt = EngineHalt::legacy(opts.halt.clone());
    let scope = Some(sector_scope_to_bytes(scope));
    sweep_titled(disc, reader, path, opts, scope, &halt, None)
}

/// Pass 2..N of a multipass rip: re-read the bad ranges recorded in the
/// sidecar mapfile and try to recover them.
///
/// The walk is LARGEST-RANGE-FIRST (ties: lowest LBA first), not
/// positional: the big `NonTrimmed` regions are usually sweep skip-ahead
/// overshoot that reads straight back, so taking them first recovers the
/// bulk of the disc in the first minutes. Returns a [`PatchOutcome`] with
/// recovered byte counts and wedge-detection signals. Paired with
/// [`sweep()`]; caller drives the retry loop and pass dispatch.
pub fn patch(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &PatchOptions,
) -> Result<PatchOutcome> {
    let halt = EngineHalt::legacy(opts.halt.clone());
    patch_titled(disc, reader, path, opts, &halt, None, None)
}

/// [`patch()`] under the op token `op` (stop design v5 §4.2), OR'd with `opts.halt`; the
/// pass latch stays exempt. A Stop is [`EngineOutcome::Stopped`].
pub fn patch_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &Path,
    opts: &PatchOptions,
) -> EngineOutcome<PatchOutcome> {
    let halt = EngineHalt::new(op, opts.halt.clone());
    let r = patch_titled(disc, reader, path, opts, &halt, None, None);
    EngineOutcome::from_result(r, &halt, |r| r.halted)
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
    reader: &mut dyn SectorSource,
    iso_path: &Path,
    job: &Job,
    opts: &MultipassOpts,
    sink: &dyn Sink,
) -> Result<MultipassResult> {
    multipass_rip_staged(disc, reader, iso_path, job, opts, None, sink)
}

/// [`multipass_rip`] for an MKV deliverable staged through an image: with `scope`
/// (from [`crate::mkv_staging_scope`]) the sweep and patch passes read only those sectors.
pub fn multipass_rip_staged(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    iso_path: &Path,
    job: &Job,
    opts: &MultipassOpts,
    scope: Option<&[(u32, u32)]>,
    sink: &dyn Sink,
) -> Result<MultipassResult> {
    // Every recovery primitive sleeps through damage cooldowns, emitting no
    // progress ticks, so `should_cancel` can't be polled while waiting. Run the
    // whole multipass under one halt token so Stop works mid-cooldown too.
    crate::run::with_cancel_watcher(sink, |halt| {
        let halt = EngineHalt::legacy(Some(halt.clone())).with_watched_sink(sink);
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

/// [`multipass_rip`] under the op token `op` (stop design v5 §4.2): every pass and the
/// pass boundaries observe it. A Stop is [`EngineOutcome::Stopped`].
pub fn multipass_rip_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    iso_path: &Path,
    job: &Job,
    opts: &MultipassOpts,
    sink: &dyn Sink,
) -> EngineOutcome<MultipassResult> {
    // §4.2: "ST-E1 stops depending on [the watchers], because the op token is observed
    // directly"; the Sink's `should_cancel` stays a cancel input.
    let halt = EngineHalt::new(op, None).with_sink(sink);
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
    EngineOutcome::from_result(r, &halt, |r| r.halted)
}
