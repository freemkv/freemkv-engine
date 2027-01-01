//! freemkv's recovery strategy — relocated here from libfreemkv per the
//! engine-split design (see this crate's top-level docs).
//!
//! `mapfile.rs` (the ddrescue-format damage record), `read_error.rs` (the read-error
//! policy), `section_recover.rs` and `patch.rs` (the patch passes), `whole_disc.rs` (the
//! decrypting whole-disc reader), `names.rs` (the decrypted-name rename of a finished image,
//! and its undo) and the private `sweep.rs` consumer. The copy dispatch lives here; the sweep
//! producer is `sweep_pass.rs`, beside `errors.rs`, `image_file.rs`, `pipeline.rs`, `scope.rs`.

use crate::engine_halt::{EngineHalt, EngineOutcome};
use libfreemkv::error::{Error, Result};
use libfreemkv::sector::SectorSource;

use errors::classify_pass_abort;
pub(crate) use errors::{is_damage_candidate, is_key_stop, is_read_fault};
use errors::{require_full_read, setup_fault};
use image_file::drop_names_undo;
pub(crate) use image_file::{
    ImageState, IsoLen, MIN_CUT_IMAGE, cut_if_checked, image_state, iso_len_from_metadata,
    may_lack_titles, no_image, output_is_regular, output_must_sync, stale_mapfile_removed,
    titles_staged_in,
};
pub use image_file::{ensure_titles_staged, ensure_whole_image};
pub(crate) use pipeline::{
    BufPool, BufReturn, IMAGE_PERSIST_INTERVAL, ImageFile, SendStall, finish_bounded_disowning,
    image_write_failed, pass_failure, record_durably, saved_at_stop, send_bounded,
    sweep_queue_depth,
};
use pipeline::{FILL_ITEM_BYTES, note_teardown};
#[cfg(test)]
use pipeline::{finish_bounded, send_bounded_within};
pub(crate) use scope::{
    outside_scope, progress_title, scope_of_pass, sector_scope_to_bytes, sweep_scope,
};
#[cfg(test)]
use sweep_pass::SweepBar;
use sweep_pass::sweep_linked;

pub(crate) use patch::patch_titled;
pub use patch::{patch, patch_with};
pub(crate) use read_error::medium_absent;

#[cfg(test)]
#[path = "mod_pass_abort_tests.rs"]
mod pass_abort_tests;

/// [`copy()`] under the op token `op` (stop design v5 §4.2): the token is observed at every
/// read, pause and hand-off, OR'd with `opts.halt`. A Stop is [`EngineOutcome::Stopped`].
pub fn copy_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &CopyOptions,
) -> EngineOutcome<CopyResult> {
    let halt = EngineHalt::new(op, opts.halt.clone());
    let r = copy_in(disc, reader, path, opts, &halt);
    EngineOutcome::from_result(r, &halt, |r| r.halted)
}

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
    path: &std::path::Path,
    opts: &CopyOptions,
) -> Result<CopyResult> {
    copy_in(
        disc,
        reader,
        path,
        opts,
        &EngineHalt::legacy(opts.halt.clone()),
    )
}

// `copy` under `halt` (its `opts.halt` is already in it).
pub(crate) fn copy_in(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &CopyOptions,
    halt: &EngineHalt<'_>,
) -> Result<CopyResult> {
    copy_titled(disc, reader, path, opts, halt, None)
}

// `copy_in` reporting `main_title` (an index into `disc.titles`; `None`: title 0) as the main
// title in its sweep's or patch's progress.
pub(crate) fn copy_titled(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &CopyOptions,
    halt: &EngineHalt<'_>,
    main_title: Option<usize>,
) -> Result<CopyResult> {
    let _awake = crate::KeepAwake::acquire();
    // Pre-flight decrypt gate: without it, a decrypting copy of an encrypted disc
    // with no usable key would silently write ciphertext to the ISO and still
    // return Ok at exit 0. `--raw` (opts.decrypt == false) makes this a no-op.
    crate::resolve::ensure_decryptable_with(disc, !opts.decrypt, opts.keys.as_ref())?;
    // AACS BD Pre-recorded 0.953 §3.7 Note: "PC Host shall decrypt bus-encrypted Clip AV
    // stream file". One the drive's bus map could not locate would land here still encrypted.
    libfreemkv::sector::bus_removal::ensure_image_debussable(reader)?;
    // A zero-capacity disc (READ CAPACITY failed during scan, swallowed to 0) drives
    // every resume/complete decision below off `capacity_bytes == 0` and writes a
    // 0-byte ISO reported as done. Reject it here, before dispatch, as `Error::EmptyImage`.
    disc.image_read_sectors()?;
    // Mapfile-driven resume dispatch, shared by plain and `--multipass` copies: an
    // interrupted run leaves a crash-safe mapfile, so re-issuing must resume, not
    // re-sweep from 0. Multipass also dispatches to patch on retryable bytes.
    let mf_path = disc.mapfile_for(path);
    // The pass it dispatches to settles again and skips what this could not settle.
    names::settle_before_pass(path);
    if mf_path.try_exists().map_err(Error::from)? {
        // A corrupt map restarts clean, as the sweep's own resume does; an unreadable one fails.
        let mut map = match mapfile::Mapfile::load(&mf_path) {
            Ok(map) => map,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                tracing::info!("copy dispatch: → sweep (mapfile is corrupt/unparseable)");
                return sweep_internal(disc, reader, path, opts, false, halt, main_title);
            }
            Err(e) => return Err(Error::from(e)),
        };
        // Another disc's map with no image beside it guards no data (a consumer deleted the
        // ISO after muxing it): start fresh instead of refusing every later rip.
        let identity = mapfile::check_mapfile_identity(&map, disc, opts.keys.as_ref());
        if identity.is_err() && no_image(path)? {
            tracing::info!("copy dispatch: → sweep (another disc's mapfile has no image)");
            return sweep_internal(disc, reader, path, opts, false, halt, main_title);
        }
        // BEFORE any resume decision, including "already complete" below: a wrong
        // disc whose predecessor finished would otherwise report the job done
        // having never touched the disc actually in the drive.
        identity.map_err(Error::from)?;
        // A scoped (MKV-staging) image resumed as iso://: the gate above proved every
        // stream file is now located, so widen it and let the dispatch fill the rest.
        if map.scope().is_some() {
            map.clear_scope();
            map.flush().map_err(Error::from)?;
        }
        if map.is_raw().is_some_and(|raw| raw == opts.decrypt) {
            // An image of the other raw/decrypt mode: resuming or patching it would mix the two.
            tracing::warn!("copy dispatch: image is in the other raw/decrypt mode; overwriting it");
            return sweep_internal(disc, reader, path, opts, false, halt, main_title);
        }
        let stats = map.stats();
        let disc_size = disc.capacity_bytes;
        let covers_disc = map.total_size() == disc_size;
        let bad_bytes = stats.bytes_pending + stats.bytes_unreadable;
        tracing::info!(
            "copy dispatch: disc={} map={} covers={} multipass={} good={} nontried={} pending={} unreadable={}",
            disc_size,
            map.total_size(),
            covers_disc,
            opts.multipass,
            stats.bytes_good,
            stats.bytes_nontried,
            stats.bytes_pending,
            stats.bytes_unreadable,
        );
        // Mapfile and ISO are separate files; checking only the mapfile risks a false
        // "disc complete" verdict when the image was removed/truncated. Classify via
        // `iso_len_from_metadata`, not `unwrap_or(0)`, so a stat blip can't re-rip a disc.
        let image = image_state(path, disc_size)?;
        let iso_len = image.len;
        // Fully attempted but the image cut short: the resumed sweep keeps what it still holds
        // (damage recovered since may not read twice) and reads the rest again.
        if covers_disc && stats.bytes_nontried == 0 && image.is_short() && iso_len >= 2048 {
            tracing::info!("copy dispatch: → sweep resume (the image was cut)");
            return sweep_internal(disc, reader, path, opts, true, halt, main_title);
        }
        // Fully attempted, but the image is gone. Nothing below would read those sectors again:
        // there is no NonTried range, a patch refuses the image and a terminal result has none.
        // Start over. (A longer image still holds them all.)
        if covers_disc && stats.bytes_nontried == 0 && image.is_short() {
            tracing::info!(
                "copy dispatch: → sweep (disc fully attempted but ISO is {} — {} of {} bytes)",
                if iso_len == 0 {
                    "missing/empty"
                } else {
                    "truncated"
                },
                iso_len,
                disc_size,
            );
            return sweep_internal(disc, reader, path, opts, false, halt, main_title);
        }
        // `bytes_nontried == 0` is implied by `bad_bytes == 0` (subset), so inverting it is an
        // equivalent mutant — don't chase it.
        if covers_disc && bad_bytes == 0 && stats.bytes_nontried == 0 {
            // Every sector is Finished AND the image holds them all —
            // a prior copy completed. Re-issuing the command is a no-op
            // (don't re-sweep a finished ISO).
            return without_a_pass(path, &image, &map, reader, halt);
        }
        if !covers_disc {
            // Mapfile capacity != disc capacity: force a full (non-resume) sweep so
            // [0, disc_size) is covered fresh. Under-cover would abandon the readable
            // tail; over-cover would let a resume sweep read LBAs past disc capacity.
            tracing::info!(
                "copy dispatch: → sweep (covers_disc=false, resume=false, map={}, disc={})",
                map.total_size(),
                disc_size,
            );
            return sweep_internal(disc, reader, path, opts, false, halt, main_title);
        }
        // NonTried bytes mean a prior sweep was halted (Ctrl-C/crash) mid-way — route
        // to resume sweep FIRST, even with retryable bytes present, since patch only
        // revisits bad ranges, never NonTried ones (also the plain-copy resume path).
        if stats.bytes_nontried > 0 {
            tracing::info!(
                "copy dispatch: → sweep resume (covers_disc=true, \
                 nontried={}, retryable={})",
                stats.bytes_nontried,
                stats.bytes_retryable,
            );
            return sweep_internal(disc, reader, path, opts, true, halt, main_title);
        }
        // From here covers_disc=true and nontried=0: the whole disc was
        // attempted. Only the retry/patch decision differs by mode.
        if opts.multipass {
            if stats.bytes_retryable > 0 {
                tracing::info!(
                    "copy dispatch: → patch (retryable={})",
                    stats.bytes_retryable,
                );
                return patch_internal(disc, reader, path, opts, halt, main_title);
            }
            // Fallthrough: nontried=0, retryable=0 — all sectors attempted, remaining
            // bad bytes are already Unreadable. Resume sweep/patch would both be
            // no-ops, so return the terminal result immediately.
            tracing::info!(
                "copy dispatch: all bad sectors already Unreadable \
                 (retryable=0, nontried=0) — returning terminal result",
            );
            return without_a_pass(path, &image, &map, reader, halt);
        }
        // Plain copy has no patch pass and the sweep aborts on the first read error,
        // so a fully-attempted mapfile with bad bytes is terminal. Re-running must
        // not restart from sector 0, so return terminal to surface the failure.
        tracing::info!(
            "copy dispatch: plain copy, disc fully attempted (bad={}) — terminal result",
            bad_bytes,
        );
        return without_a_pass(path, &image, &map, reader, halt);
    }
    sweep_internal(disc, reader, path, opts, false, halt, main_title)
}

// What goes in the mapfile's `# Rescue Logfile. Created by …` header — must name the crate that
// actually wrote the file.
pub(crate) const MAPFILE_CREATOR: &str = concat!("freemkv-engine v", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
#[path = "mod_sleep_secs_or_halt_tests.rs"]
mod sleep_secs_or_halt_tests;

#[cfg(test)]
#[path = "mod_mapfile_creator_tests.rs"]
mod mapfile_creator_tests;

// The batch size a sweep reads in, before AACS unit alignment. `None` means
// "the mode's default" (skip-on-error: one ECC block; clean: the larger
// optical batch). A zero request is clamped to 1 so `pos` keeps advancing.
pub(crate) fn sweep_batch_sectors(
    requested: Option<u16>,
    skip_on_error: bool,
    format: libfreemkv::DiscFormat,
) -> u16 {
    match requested {
        Some(b) => b.max(1),
        None if skip_on_error => format.ecc_block_sectors(),
        None => DEFAULT_BATCH_SECTORS_OPTICAL,
    }
}

// The result of a copy with no pass to run. No pass compares the disc with the image, so it is
// done here; an unanswered check leaves the result as it was, and a Stop by then ends it as one.
fn without_a_pass(
    path: &std::path::Path,
    image: &ImageState,
    map: &mapfile::Mapfile,
    reader: &mut dyn SectorSource,
    halt: &EngineHalt<'_>,
) -> Result<CopyResult> {
    let check = patch::refuse_another_disc(path, map, reader, halt, false)?;
    // The image holds the whole disc either way: a cut that fails does not fail the copy.
    if let Err(e) = cut_if_checked(path, image, check == patch::DiscCheck::Same) {
        tracing::warn!(target: "freemkv::disc", error = %e, "the image's excess could not be cut");
    }
    let stats = map.stats();
    halt.note_retryable(stats.bytes_retryable);
    halt.note_blanked(map.blanked());
    let mut result = CopyResult::new(
        map.total_size(),
        stats.bytes_good,
        stats.bytes_unreadable,
        stats.bytes_pending,
        0,
        halt.is_cancelled(),
    );
    result.complete &= halt.blanked() == 0;
    Ok(result)
}

fn sweep_internal(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &CopyOptions,
    resume: bool,
    halt: &EngineHalt<'_>,
    main_title: Option<usize>,
) -> Result<CopyResult> {
    let sweep_opts = SweepOptions {
        decrypt: opts.decrypt,
        resume,
        batch_sectors: None,
        skip_on_error: opts.multipass,
        progress: opts.progress,
        halt: opts.halt.clone(),
        keys: opts.keys.clone(),
    };
    sweep_titled(disc, reader, path, &sweep_opts, None, halt, main_title)
}

fn patch_internal(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &CopyOptions,
    halt: &EngineHalt<'_>,
    main_title: Option<usize>,
) -> Result<CopyResult> {
    let patch_opts = PatchOptions {
        keys: opts.keys.clone(),
        ..PatchOptions::for_patch_pass(opts.decrypt, opts.progress, opts.halt.clone())
    };
    let pr = patch::patch_titled(disc, reader, path, &patch_opts, halt, main_title, None)?;
    if pr.wedged_exit {
        tracing::warn!(
            target: "freemkv::disc",
            phase = "patch_done",
            bytes_recovered = pr.bytes_recovered_this_pass,
            halted = pr.halted,
            wedged_exit = true,
            "Patch ended early: the drive stopped answering reads"
        );
    } else {
        tracing::info!(
            target: "freemkv::disc",
            phase = "patch_done",
            bytes_recovered = pr.bytes_recovered_this_pass,
            halted = pr.halted,
            wedged_exit = false,
            "Patch completed"
        );
    }
    let mut result = CopyResult::new(
        pr.bytes_total,
        pr.bytes_good,
        pr.bytes_unreadable,
        pr.bytes_pending,
        pr.bytes_recovered_this_pass,
        pr.halted,
    );
    result.complete &= halt.blanked() == 0;
    Ok(result)
}

/// Pass 1 of a multipass rip: walk the disc forward, write every readable
/// sector into `path`, and record the result in the sidecar mapfile. With
/// `skip_on_error: true`, a bad sector zero-fills + marks `NonTrimmed` and
/// the sweep keeps going (jumping ahead through dense damage); without it,
/// the first read failure aborts.
///
/// One pass only: [`copy()`] picks between this and [`patch()`] from the mapfile, and
/// [`crate::multipass_rip`] runs the whole sweep-and-patch loop.
/// A resume over a scoped (MKV-staging) mapfile widens it to the whole disc.
pub fn sweep(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &SweepOptions,
) -> Result<CopyResult> {
    sweep_in(
        disc,
        reader,
        path,
        opts,
        None,
        &EngineHalt::legacy(opts.halt.clone()),
    )
}

/// [`sweep()`] under the op token `op`, as [`copy_with`].
pub fn sweep_with(
    op: &libfreemkv::Halt,
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &SweepOptions,
) -> EngineOutcome<CopyResult> {
    let halt = EngineHalt::new(op, opts.halt.clone());
    let r = sweep_in(disc, reader, path, opts, None, &halt);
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
    path: &std::path::Path,
    opts: &SweepOptions,
    scope: &[(u32, u32)],
) -> Result<CopyResult> {
    let halt = EngineHalt::legacy(opts.halt.clone());
    sweep_in(
        disc,
        reader,
        path,
        opts,
        Some(sector_scope_to_bytes(scope)),
        &halt,
    )
}

#[cfg(test)]
thread_local! {
    // The longest gap fill this thread's sweeps sent.
    static LONGEST_FILL: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    // The error this thread's passes get from a teardown that did end: an abandoned output.
    pub(crate) static TEARDOWN_ERROR: std::cell::Cell<Option<fn() -> Error>> =
        const { std::cell::Cell::new(None) };
    // Undecryptable units in the first batch each of this thread's passes writes.
    pub(crate) static FIRST_BLANKED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

// A sweep under `halt`, which already holds `opts.halt`.
pub(crate) fn sweep_in(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &SweepOptions,
    scope: Option<Vec<(u64, u64)>>,
    halt: &EngineHalt<'_>,
) -> Result<CopyResult> {
    sweep_titled(disc, reader, path, opts, scope, halt, None)
}

// `sweep_in` reporting `main_title` (an index into `disc.titles`; `None`: title 0) as the
// main title in its progress.
pub(crate) fn sweep_titled(
    disc: &libfreemkv::Disc,
    reader: &mut dyn SectorSource,
    path: &std::path::Path,
    opts: &SweepOptions,
    scope: Option<Vec<(u64, u64)>>,
    halt: &EngineHalt<'_>,
    main_title: Option<usize>,
) -> Result<CopyResult> {
    let _awake = crate::KeepAwake::acquire();
    halt.linked(|lib| sweep_linked(disc, reader, path, opts, scope, halt, lib, main_title))
}

#[derive(Default)]
pub struct CopyOptions<'a> {
    pub decrypt: bool,
    pub multipass: bool,
    pub progress: Option<&'a dyn libfreemkv::Events>,
    pub halt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The rip's up-front key set (KU §3.2): a decrypting pass reads through its whole-disc
    /// reader and gates on it, with no lookup. `None` holds no key: a decrypting pass over an
    /// AACS disc refuses (E7022) whatever keys the disc banked (KU-X1).
    pub keys: Option<libfreemkv::keys::KeyRing>,
}

#[derive(Debug, Clone, Copy)]
pub struct CopyResult {
    pub bytes_total: u64,
    pub bytes_good: u64,
    pub bytes_unreadable: u64,
    pub bytes_pending: u64,
    pub recovered_this_pass: u64,
    /// Nothing pending AND nothing permanently lost AND not interrupted, as
    /// [`CopyResult::new`] derives it from the counts. May be narrowed after that, never
    /// widened: also false when a staged rip's titles miss sectors outside its scope (or that
    /// cannot be told), when units that could not be decrypted are not usable anywhere in the
    /// image (their number is recorded, not their places), or when the recovery it belongs to is
    /// incomplete. Read it; do not work it out from the counts.
    pub complete: bool,
    pub halted: bool,
}

impl CopyResult {
    // THE definition of a finished copy: no bytes left to retry, none
    // permanently lost, pass not interrupted. Previously each of five call
    // sites re-derived this and disagreed, reporting a lossy/cancelled rip complete.
    pub(crate) fn new(
        bytes_total: u64,
        bytes_good: u64,
        bytes_unreadable: u64,
        bytes_pending: u64,
        recovered_this_pass: u64,
        halted: bool,
    ) -> Self {
        CopyResult {
            bytes_total,
            bytes_good,
            bytes_unreadable,
            bytes_pending,
            recovered_this_pass,
            complete: bytes_pending == 0 && bytes_unreadable == 0 && !halted,
            halted,
        }
    }
}

/// Options for [`sweep()`] (Pass 1 / forward sequential pass).
///
/// Named `Disc::sweep` before 1.6.0, when recovery moved out of libfreemkv
/// and the receiver became a `&Disc` argument.
// KU-E0 (keys-upfront-design §8.2): "`Default` for `SweepOptions`, `PatchOptions`".
#[derive(Default)]
pub struct SweepOptions<'a> {
    pub decrypt: bool,
    pub resume: bool,
    pub batch_sectors: Option<u16>,
    pub skip_on_error: bool,
    pub progress: Option<&'a dyn libfreemkv::Events>,
    pub halt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The rip's up-front key set (KU §3.2): a decrypting pass reads through its whole-disc
    /// reader and gates on it, with no lookup. `None` holds no key: a decrypting pass over an
    /// AACS disc refuses (E7022) whatever keys the disc banked (KU-X1).
    pub keys: Option<libfreemkv::keys::KeyRing>,
}

/// Options for [`patch()`] (Pass N retry pass over bad ranges).
// KU-E0 (keys-upfront-design §8.2): "`Default` for `SweepOptions`, `PatchOptions`".
#[derive(Default)]
pub struct PatchOptions<'a> {
    pub decrypt: bool,
    /// Labels the reported [`PassKind`](libfreemkv::progress::PassKind) only
    /// (1 → Scrape, >1 → Trim). It does NOT size any read: the handler chain
    /// owns read sizing and bisection.
    pub block_sectors: Option<u16>,
    /// Diagnostics only — logged as `recovery=` at pass start and read by
    /// nothing. Per-read effort is the handler chain's `ReadParams`.
    pub full_recovery: bool,
    /// Labels the reported [`PassKind`](libfreemkv::progress::PassKind) only.
    /// It does NOT order the walk: `PatchCtx::run` sorts the bad ranges by
    /// (size desc, pos asc), a total order over disjoint runs, so any
    /// pre-ordering is unobservable.
    pub reverse: bool,
    /// Echoed verbatim into [`PatchOutcome::wedged_threshold`] for the caller
    /// to render. Nothing counts wedged reads against it — `wedged_exit` is set
    /// from a handler's transport fault.
    pub wedged_threshold: u64,
    pub progress: Option<&'a dyn libfreemkv::Events>,
    pub halt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The rip's up-front key set (KU §3.2): a decrypting pass reads through its whole-disc
    /// reader and gates on it, with no lookup. `None` holds no key: a decrypting pass over an
    /// AACS disc refuses (E7022) whatever keys the disc banked (KU-X1).
    pub keys: Option<libfreemkv::keys::KeyRing>,
}
impl<'a> PatchOptions<'a> {
    /// THE tuning preset for a Pass-N patch pass, shared by every caller (`patch_internal`,
    /// `multipass_rip`'s patch loop and the staged pass in `plan.rs`) so they can't drift
    /// apart on a future tuning change.
    ///
    /// `block_sectors: Some(32)` no longer sizes any read — the handler chain
    /// (`section_recover.rs`) owns read sizing/bisection now. It only survives as the pass
    /// LABEL (>1 = Trim, 1 = Scrape). `full_recovery` is diagnostics-only; `wedged_threshold`
    /// is reported, not enforced.
    pub fn for_patch_pass(
        decrypt: bool,
        progress: Option<&'a dyn libfreemkv::Events>,
        halt: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        PatchOptions {
            decrypt,
            block_sectors: Some(32),
            full_recovery: true,
            reverse: true,
            wedged_threshold: 50,
            progress,
            halt,
            keys: None,
        }
    }
}

/// Result returned by [`patch()`].
#[derive(Debug)]
pub struct PatchOutcome {
    pub bytes_total: u64,
    pub bytes_good: u64,
    pub bytes_unreadable: u64,
    pub bytes_pending: u64,
    pub bytes_recovered_this_pass: u64,
    pub halted: bool,
    pub wedged_exit: bool,
    pub wedged_threshold: u64,
}

// Snap a mapfile byte-range out to whole sectors (start down, end up) — an unaligned offset
// truncates the LBA and records corrupt bytes `Finished`.
pub(super) fn snap_to_sectors(pos: u64, len: u64) -> (u64, u64) {
    use section_recover::SECTOR;
    let start = pos - pos % SECTOR;
    if len == 0 {
        return (start, 0);
    }
    let end_u128 = (pos as u128 + len as u128).div_ceil(SECTOR as u128) * SECTOR as u128;
    let max_end = (u64::MAX / SECTOR) * SECTOR;
    let end = end_u128.min(max_end as u128) as u64;
    (start, end.saturating_sub(start))
}

// Pass 1's wedge-avoidance pause: `secs`, cut short within one `WAIT_SLICE` of a cancel.
// §4.2: "`sleep_secs_or_halt`'s `None` arm … is deleted" — every pause is halt-aware.
// Returns `true` when a cancel cut the pause short.
pub(crate) fn sleep_secs_or_halt(secs: u64, halt: &EngineHalt<'_>) -> bool {
    if secs == 0 {
        return false;
    }
    halt.wait(std::time::Duration::from_secs(secs))
}

const DEFAULT_BATCH_SECTORS_OPTICAL: u16 = 60;

mod errors;
mod image_file;
#[cfg(test)]
mod ku_tests;
pub(crate) mod mapfile;
mod names;
mod patch;
mod pipeline;
mod read_error;
mod scope;
mod section_recover;
mod sweep;
mod sweep_pass;
#[cfg(test)]
mod test_images;
mod whole_disc;
pub(crate) use mapfile::abandoned_writer_alive;
pub(crate) use names::finish_image_names;
pub(crate) use whole_disc::whole_disc_decrypting_reader;

// The mapfile-backed main-title bad-byte reader, used by the multipass
// abort-on-loss gate. `pub` so the engine can re-export it: a front-end reads
// it here rather than the (now-removed) libfreemkv method.
pub use patch::bytes_bad_in_title_from_mapfile;

/// One-shot progress snapshot built from a mapfile on disk plus the title.
/// Reads + parses the mapfile HERE so a front-end (autorip) gets a fully
/// rendered [`libfreemkv::progress::PassProgress`] without ever touching
/// mapfile internals — used for the pass-boundary paint (before the live
/// callback stream begins) and the terminal done-card verdict. Returns `None`
/// if the mapfile can't be read. `work_done`/`work_total` are `0`: this is a
/// point-in-time snapshot, not a per-pass progress tick. Relocated from
/// libfreemkv in the engine split (the mapfile it reads now lives here).
pub fn progress_snapshot_from_mapfile(
    mapfile_path: &std::path::Path,
    title: Option<&libfreemkv::DiscTitle>,
    kind: libfreemkv::progress::PassKind,
    bytes_total_disc: u64,
) -> Option<libfreemkv::progress::PassProgress> {
    // `None` here means "no card to paint" and makes no cleanliness claim, so
    // absent and corrupt may both yield None — but corruption must not pass
    // unremarked, which is what `.ok()?` did.
    let map = mapfile::load_if_present(mapfile_path).ok().flatten()?;
    let stats = map.stats();
    // MAYBE set = not-yet-good (NonTrimmed/NonScraped/Unreadable), excluding
    // NonTried (the unread remainder) — same set the live patch emitter uses.
    let maybe = map.ranges_with(&mapfile::damage_sector_statuses());
    let (main_bad, located) = patch::title_damage(title, &maybe, map.scope());
    Some(libfreemkv::progress::PassProgress {
        kind,
        work_done: 0,
        work_total: 0,
        bytes_good_total: stats.bytes_good,
        bytes_unreadable_total: stats.bytes_unreadable,
        bytes_pending_total: stats.bytes_pending,
        bytes_retryable_total: stats.bytes_retryable,
        bytes_total_disc,
        disc_duration_secs: title.map(|t| t.duration_secs),
        bytes_bad_in_main_title: main_bad,
        main_title_duration_secs: title.map(|t| t.duration_secs),
        main_title_size_bytes: title.map(|t| t.size_bytes),
        located,
    })
}

#[cfg(test)]
#[path = "mod_snap_tests.rs"]
mod snap_tests;

// A stallable consumer, shared by the send- and finish-side bounded-pipeline tests.
#[cfg(test)]
#[path = "mod_stall_fixtures_tests.rs"]
mod stall_fixtures;

// The producer-side handoff guard: what happens to a `send` when the
// consumer is ALIVE but not draining. Pins the fix for a plain
// `Pipeline::send` parking forever on a stalled (not dead) consumer.
#[cfg(test)]
#[path = "mod_send_bounded_tests.rs"]
mod send_bounded_tests;

// The join-side half of the same guarantee `send_bounded_tests` pins: a Stop that gets the
// producer out must not then block forever in `Pipeline::finish` on the same stalled consumer.
#[cfg(test)]
#[path = "mod_finish_bounded_tests.rs"]
mod finish_bounded_tests;

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mod_resume_decision_tests.rs"]
mod resume_decision_tests;

#[cfg(test)]
#[path = "mod_snapshot_tests.rs"]
mod snapshot_tests;

// The shipped Pass-N patch preset, pinned, so it's load-bearing rather than dead literals.
#[cfg(test)]
#[path = "mod_patch_preset_tests.rs"]
mod patch_preset_tests;

// End-to-end sweep contracts over a synthetic reader: resume reconciliation, stops,
// progress and the consumer hand-off.
#[cfg(test)]
#[path = "mod_sweep_contract_tests.rs"]
mod sweep_contract_tests;
