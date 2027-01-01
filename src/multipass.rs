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

/// Milliseconds per second — the byte-loss→time conversion base.
const MILLIS_PER_SEC: f64 = 1000.0;

/// Bytes in one optical sector — the unit damage is scored in.
pub(crate) const SECTOR_BYTES: u64 = 2048;

// Typical average playback bitrates (bytes/sec) by video class, the estimate a title gets when
// it reports neither a usable size nor a usable duration. Averages, not peaks: a lower rate
// converts the same lost bytes into MORE lost time, so the estimate errs towards reporting loss.
const SD_BYTES_PER_SEC: f64 = 6_000_000.0 / 8.0;
const HD_BYTES_PER_SEC: f64 = 30_000_000.0 / 8.0;
const UHD_BYTES_PER_SEC: f64 = 60_000_000.0 / 8.0;

/// The title's playback rate in bytes/sec, the one conversion between lost bytes and lost time.
///
/// Its own size over its own duration when it has both. A missing size is taken from its
/// extents and a missing duration from its clips; when either is still missing, a typical
/// rate for the title's video (UHD, HD or SD, else its container: a program stream is DVD-class,
/// a transport stream Blu-ray-class). Always finite and positive, so missing metadata never
/// leaves a loss unmeasured.
pub fn title_bytes_per_sec(title: &libfreemkv::DiscTitle) -> f64 {
    let size = if title.size_bytes > 0 {
        title.size_bytes
    } else {
        title
            .extents
            .iter()
            .map(|e| u64::from(e.sector_count) * SECTOR_BYTES)
            .sum()
    };
    let usable = |d: f64| d.is_finite() && d > 0.0;
    let duration = if usable(title.duration_secs) {
        title.duration_secs
    } else {
        title
            .clips
            .iter()
            .map(|c| c.duration_secs)
            .filter(|d| usable(*d))
            .sum()
    };
    if size > 0 && usable(duration) {
        let bps = size as f64 / duration;
        if usable(bps) {
            return bps;
        }
    }
    format_bytes_per_sec(title)
}

// The typical rate for a title's video class, for a title whose size or duration is missing.
fn format_bytes_per_sec(title: &libfreemkv::DiscTitle) -> f64 {
    use libfreemkv::Resolution as R;
    let video = title.streams.iter().find_map(|s| match s {
        libfreemkv::Stream::Video(v) if !v.secondary => Some(v.resolution),
        _ => None,
    });
    match video {
        Some(R::R2160p | R::R4320p) => UHD_BYTES_PER_SEC,
        Some(R::R720p | R::R1080i | R::R1080p) => HD_BYTES_PER_SEC,
        Some(R::R480i | R::R480p | R::R576i | R::R576p) => SD_BYTES_PER_SEC,
        Some(R::Unknown) | None => match title.content_format {
            libfreemkv::ContentFormat::MpegPs | libfreemkv::ContentFormat::DvdPs => {
                SD_BYTES_PER_SEC
            }
            libfreemkv::ContentFormat::BdTs => HD_BYTES_PER_SEC,
        },
    }
}

/// Milliseconds of `title`'s playback that `bad_bytes` of it hold, at [`title_bytes_per_sec`].
pub fn lost_ms_in_title(title: &libfreemkv::DiscTitle, bad_bytes: u64) -> f64 {
    if bad_bytes == 0 {
        return 0.0;
    }
    bad_bytes as f64 / title_bytes_per_sec(title) * MILLIS_PER_SEC
}

/// The engine's one loss verdict over the ripped titles: what was lost and whether it aborts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LossVerdict {
    /// Damaged bytes (unreadable or still retryable) under the deliverable's scope: the whole disc
    /// for an ISO, inside the titles for a mux, and the whole disc's when a title has no extents to
    /// scope by.
    pub lost_bytes: u64,
    /// Playback milliseconds lost in the titles. NaN when a damaged title has no extents, so
    /// its share of the damage cannot be timed: the loss is then reported in bytes only.
    pub lost_ms: f64,
    /// The loss exceeds the tolerance: `abort_on_lost_secs == 0` aborts on any lost byte, a
    /// positive tolerance on more lost time than that. Titles that can be timed count even
    /// when another cannot; a loss with no timed part never exceeds a positive tolerance
    /// (a rip is never stopped for missing metadata).
    pub aborts: bool,
}

/// The loss verdict for `titles` over the damaged `bad_ranges`, against
/// `abort_on_lost_secs` (already [`effective_abort_secs`] for an ISO).
pub fn loss_verdict(
    is_iso_output: bool,
    titles: &[&libfreemkv::DiscTitle],
    bad_ranges: &[(u64, u64)],
    abort_on_lost_secs: u64,
) -> LossVerdict {
    let unscopable = titles
        .iter()
        .any(|t| loss_is_unscopable(is_iso_output, t, bad_ranges));
    let lost_bytes = if is_iso_output || unscopable {
        bad_ranges.iter().map(|(_, sz)| *sz).sum()
    } else {
        titles_abort_lost_bytes(is_iso_output, titles, bad_ranges)
    };
    let (lost_ms, _) = titles_lost_ms(true, titles, bad_ranges);
    // The titles that can be timed: their loss alone may already exceed the tolerance.
    let timed_ms: f64 = titles
        .iter()
        .map(|t| end_of_recovery_lost_ms(true, t, bad_ranges).0)
        .filter(|ms| ms.is_finite())
        .sum();
    LossVerdict {
        lost_bytes,
        lost_ms,
        aborts: loss_aborts(lost_bytes, lost_ms, abort_on_lost_secs)
            || loss_aborts(0, timed_ms, abort_on_lost_secs),
    }
}

/// Does the residual loss exceed the tolerance and therefore abort the rip? The gate
/// [`loss_verdict`] applies.
///
/// `abort_on_lost_secs == 0` is byte-exact: any lost byte (or an unquantifiable NaN loss)
/// aborts; exactly zero proceeds. A positive threshold switches to the seconds gate (bytes
/// not consulted), where a NaN loss never aborts (a rip is never stopped for missing metadata).
pub fn loss_aborts(lost_bytes: u64, lost_ms: f64, abort_on_lost_secs: u64) -> bool {
    if abort_on_lost_secs == 0 {
        lost_bytes > 0 || lost_ms.is_nan()
    } else {
        should_abort_for_loss(lost_ms, (abort_on_lost_secs as f64) * MILLIS_PER_SEC)
    }
}

/// The seconds-threshold half of the gate: strictly-greater-than aborts; a NaN
/// (unquantifiable) loss does not.
pub fn should_abort_for_loss(lost_ms: f64, abort_threshold_ms: f64) -> bool {
    lost_ms.is_finite() && lost_ms > abort_threshold_ms
}

/// The loss tolerance in force: an ISO output is a whole-disc backup and tolerates no damaged
/// byte, so its configured value becomes 0 (`abort_on_lost_secs` is a muxed-output setting).
/// Units that could not be decrypted never abort: see [`MultipassOpts::abort_on_lost_secs`].
/// Front-ends that target an ISO pass their configured value through this.
pub fn effective_abort_secs(is_iso_output: bool, configured: u64) -> u64 {
    if is_iso_output { 0 } else { configured }
}

/// The damaged byte count (unreadable or still retryable) that the abort gate scopes to:
/// whole-disc for an ISO deliverable, in-title only for a muxed output (a scratched
/// menu/trailer outside the muxed title does not count for an MKV/M2TS mux). This is the RAW
/// source of truth the `abort_on_lost_secs == 0` ("perfect") gate keys on — no
/// bitrate, no float — so a zero-bitrate title can never hide loss.
///
/// Ported verbatim from autorip's `abort_lost_bytes`.
pub fn abort_lost_bytes(
    output_is_iso: bool,
    title: &libfreemkv::DiscTitle,
    bad_ranges: &[(u64, u64)],
) -> u64 {
    if output_is_iso {
        bad_ranges.iter().map(|(_, sz)| *sz).sum::<u64>()
    } else {
        libfreemkv::disc::bytes_bad_in_title(title, bad_ranges)
    }
}

/// True when loss EXISTS but cannot be scoped to the deliverable, so no honest
/// millisecond figure can be produced.
///
/// An mkv-scoped rip measures damage inside the main title's extents; a title
/// with no extents makes that measurement indistinguishable from "clean".
/// Whole-disc (ISO) scope needs no extents, so it is never unscopable.
///
/// Shared by [`abort_lost_ms`], [`measured_scope_bad`] and the live gate's
/// [`end_of_recovery_lost_ms`] so they cannot drift.
pub(crate) fn loss_is_unscopable(
    is_iso: bool,
    title: &libfreemkv::DiscTitle,
    bad_ranges: &[(u64, u64)],
) -> bool {
    !is_iso && title.extents.is_empty() && !bad_ranges.is_empty()
}

/// Milliseconds of playback lost, scoped by [`abort_lost_bytes`] and converted
/// via the title's own bytes/sec bitrate.
///
/// NaN when the loss exists but cannot be measured — see [`loss_is_unscopable`]. A NaN
/// aborts only the perfect (`0`) gate, through its byte count ([`loss_aborts`]).
pub fn abort_lost_ms(
    output_is_iso: bool,
    title: &libfreemkv::DiscTitle,
    bad_ranges: &[(u64, u64)],
    title_bytes_per_sec: f64,
) -> f64 {
    // UNSCOPABLE title: no extents means `bytes_bad_in_title` returns 0,
    // indistinguishable from "no damage" (the same failed scan zeroes the
    // bitrate). Checked before the zero-bytes return, which would otherwise win.
    if loss_is_unscopable(output_is_iso, title, bad_ranges) {
        return f64::NAN;
    }
    let lost_bytes = abort_lost_bytes(output_is_iso, title, bad_ranges);
    // Genuinely no loss is genuinely zero — NaN here would abort clean rips.
    if lost_bytes == 0 {
        return 0.0;
    }
    // Loss exists but cannot be converted to time. Every other unquantifiable
    // path answers NaN (fail-safe abort); 0.0 would silently accept it. An
    // infinite bitrate must also be rejected (lost_bytes/inf == 0.0 too).
    if !(title_bytes_per_sec.is_finite() && title_bytes_per_sec > 0.0) {
        return f64::NAN;
    }
    lost_bytes as f64 / title_bytes_per_sec * MILLIS_PER_SEC
}

// MULTIPASS STRATEGY DECISIONS: pure pass-ordering, convergence, exhaustion and
// promotion rules the loop below composes.

/// The pass plan for a rip, derived purely from `max_retries`.
///
/// Pins the loop's pass ordering: multipass (`max_retries > 0`) runs exactly one Pass-1 sweep
/// (disc → ISO) followed by `max_retries` patch passes, and the UI counts `max_retries + 2` total
/// passes (sweep + N patch + mux). Single-pass (`max_retries == 0`) plans no sweep or patch passes
/// and a `total_passes` of 0: [`multipass_rip`] then makes one sweep-or-resume pass into the
/// image, with no retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassPlan {
    /// True when the rip runs the recovery loop: a sweep, then patch passes.
    pub multipass: bool,
    /// Number of Pass-1 sweep passes (1 in multipass, 0 in single-pass).
    pub sweep_passes: u8,
    /// Number of patch retry passes (`max_retries` in multipass, 0 otherwise).
    pub patch_passes: u8,
    /// Total passes reported to the UI (sweep + N patch + mux, else 0).
    pub total_passes: u8,
}

pub fn plan_passes(max_retries: u8) -> PassPlan {
    // Capped so `total_passes` (retries + 2) still fits a u8 and counts every pass.
    let max_retries = max_retries.min(u8::MAX - 2);
    if max_retries > 0 {
        PassPlan {
            multipass: true,
            sweep_passes: 1,
            patch_passes: max_retries,
            total_passes: max_retries + 2, // sweep + retries + mux
        }
    } else {
        PassPlan {
            multipass: false,
            sweep_passes: 0,
            patch_passes: 0,
            total_passes: 0,
        }
    }
}

/// The mapfile sector statuses that count as "still bad" (not yet recovered)
/// for the muxable-scope convergence check.
///
/// Defined in [`crate::recovery::mapfile`] alongside the enum it describes;
/// re-exported here because this is the public name front-ends already use.
pub use crate::recovery::mapfile::bad_sector_statuses;

/// Scope-aware bad-byte count for the convergence check.
///
/// For ISO output the deliverable is the whole-disc image, so EVERY bad byte
/// counts (menus / trailers / anything outside a title still has to be clean).
/// For MKV/M2TS only bytes inside the muxed title's extents count — bad ranges
/// in deleted scenes / menus / trailers are not going into the output and do not
/// earn retry passes. Same scoping the abort gate uses ([`abort_lost_bytes`]) —
/// this delegates to it rather than duplicating the sum.
pub fn scope_bad_bytes(
    is_iso: bool,
    bad_ranges: &[(u64, u64)],
    title: &libfreemkv::DiscTitle,
) -> u64 {
    abort_lost_bytes(is_iso, title, bad_ranges)
}

/// [`scope_bad_bytes`] for the patch loop: `None` (unmeasured, never converges)
/// when the loss is [`loss_is_unscopable`], whose scoped count reads a false 0.
/// With no extents, out-of-title (menu/trailer) damage then also earns passes:
/// fail-safe, and bounded by the loop's no-progress stop.
pub fn measured_scope_bad(
    is_iso: bool,
    bad_ranges: &[(u64, u64)],
    title: &libfreemkv::DiscTitle,
) -> Option<u64> {
    if loss_is_unscopable(is_iso, title, bad_ranges) {
        return None;
    }
    Some(scope_bad_bytes(is_iso, bad_ranges, title))
}

/// Loop-top convergence gate: the muxable scope is 100% recovered (nothing left
/// to retry) exactly when its scope-aware bad-byte count is zero.
pub fn scope_converged(mux_scope_bad: u64) -> bool {
    mux_scope_bad == 0
}

/// Loop-bottom exhaustion gate: a patch pass made progress iff it recovered a
/// non-zero number of bytes. `recovered == 0` means no future pass with the same
/// drive state will help, so the loop gives up and muxes on what it has.
pub fn patch_made_progress(recovered: u64) -> bool {
    recovered != 0
}

/// The unified per-pass convergence decision, composed from the two gates the
/// loop applies ([`scope_converged`] at the top of each iteration and
/// [`patch_made_progress`] at the bottom). This is the single canonical
/// multipass strategy fn every front-end shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchDecision {
    /// Muxable scope fully recovered — stop retrying, proceed to mux.
    Converged,
    /// Last pass recovered nothing — stop retrying, mux on what we have.
    NoProgress,
    /// Keep retrying.
    Continue,
}

pub fn patch_pass_decision(mux_scope_bad: u64, recovered: Option<u64>) -> PatchDecision {
    if scope_converged(mux_scope_bad) {
        PatchDecision::Converged
    } else if matches!(recovered, Some(r) if !patch_made_progress(r)) {
        PatchDecision::NoProgress
    } else {
        PatchDecision::Continue
    }
}

/// [`patch_pass_decision`] when the muxable scope may not have been measurable.
///
/// `None` means the mapfile — the only place the scope can be read from —
/// could not be loaded. The distinction is load-bearing because ZERO and
/// UNKNOWN take opposite branches: zero is `Converged` ("nothing bad left, go
/// mux"), and an unknown scope substituted with any zero-valued fallback
/// therefore ENDS the recovery on the strength of a read that failed. Unknown
/// converges never; the no-progress rule still applies, since "the last pass
/// recovered nothing" is measured from the pass itself, not from the mapfile.
pub(crate) fn patch_pass_decision_measured(
    mux_scope_bad: Option<u64>,
    recovered: Option<u64>,
) -> PatchDecision {
    match mux_scope_bad {
        Some(bad) => patch_pass_decision(bad, recovered),
        None if matches!(recovered, Some(r) if !patch_made_progress(r)) => {
            PatchDecision::NoProgress
        }
        None => PatchDecision::Continue,
    }
}

/// Loop-top convergence gate for the patch retry loop, guarding the fail-open
/// the bare [`patch_pass_decision_measured`] can't see: `Converged` fires on
/// `scope_bad == 0`, but an EMPTY mapfile (Pass 1 read ZERO bytes) ALSO has
/// zero bad bytes. "Nothing bad recorded" is not "everything good", so require
/// the recovery actually read something (`bytes_good > 0`) first: a complete
/// Pass 1 still converges and skips redundant passes; an empty mapfile (or a
/// `None`/unreadable one, which measured never converges) falls through to run
/// the pass. The server's patch loop calls this same gate.
pub fn pre_pass_converged(mux_scope_bad: Option<u64>, bytes_good: u64) -> bool {
    bytes_good > 0 && patch_pass_decision_measured(mux_scope_bad, None) == PatchDecision::Converged
}

/// The end-of-recovery promotion: once a patch pass has finished, bytes still in a "maybe" state
/// become `Unreadable` (confirmed lost). Returns the `(from, to)` statuses the loop applies.
///
/// BOTH maybe-states are promoted (`NonTrimmed` and `NonScraped`). The loop applies it to the
/// pass's scope (the map's own, else the run's, else the whole disc); what lies outside stays
/// retryable, and the loss gate counts every damage status either way.
pub fn end_of_recovery_promotion() -> (&'static [SectorStatus], SectorStatus) {
    (
        &[SectorStatus::NonTrimmed, SectorStatus::NonScraped],
        SectorStatus::Unreadable,
    )
}

/// Coarse damage tier from raw counters — the freemkv product judgment
/// (thresholds), relocated from libfreemkv. Returns the engine-owned
/// [`crate::DamageSeverity`] (defined in `outcome.rs`).
pub fn classify_damage(bad_sectors: u64, lost_ms: f64) -> crate::DamageSeverity {
    use crate::DamageSeverity::*;
    if bad_sectors == 0 {
        return Clean;
    }
    // An unquantifiable loss badges Serious: every NaN comparison is false, so
    // without this it fell through both tiers to Cosmetic.
    if lost_ms.is_nan() {
        return Serious;
    }
    if bad_sectors >= SERIOUS_SECTORS || lost_ms >= SERIOUS_LOST_MS {
        return Serious;
    }
    if bad_sectors >= MODERATE_SECTORS || lost_ms >= MODERATE_LOST_MS {
        return Moderate;
    }
    Cosmetic
}

// The damage tiers' thresholds. `DamageSeverity`'s docs state them too: change both.
const SERIOUS_SECTORS: u64 = 500;
const SERIOUS_LOST_MS: f64 = 30_000.0;
const MODERATE_SECTORS: u64 = 51;
const MODERATE_LOST_MS: f64 = 1_000.0;

// Whether a recovery pass decrypts in place, given the job's `raw` flag. Named so the
// `!job.raw` policy reads as a decision, not a stray `!`.
pub(crate) fn pass_should_decrypt(raw: bool) -> bool {
    !raw
}

// Bad bytes in sectors, as `classify_damage` scores. Rounds up: a sector with any bad byte is bad.
// `retryable_bytes` must be RETRYABLE, never `bytes_pending` (which also counts un-attempted
// `NonTried`).
fn bad_sector_count(unreadable_bytes: u64, retryable_bytes: u64) -> u64 {
    unreadable_bytes
        .saturating_add(retryable_bytes)
        .div_ceil(SECTOR_BYTES)
}

// `bad_sector_count` for the FINAL verdict, taken from the mapfile's own split so the caller
// cannot pick the field that folds in un-attempted disc (`bytes_pending`).
fn end_of_recovery_bad_sectors(stats: &MapStats) -> u64 {
    bad_sector_count(stats.bytes_unreadable, stats.bytes_retryable)
}

/// How a finished patch pass ends the loop, if it does.
///
/// A pure function over the two flags a `PatchOutcome` carries: `halted` (the user pressed
/// Stop) and `wedged_exit` (a transport fault mid-pass). `halted` wins when both are set — the
/// more specific thing to tell the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassExit {
    /// Keep going — evaluate the exhaustion gate.
    Continue,
    /// The operator pressed Stop.
    Cancelled,
    /// The transport died mid-pass. The remaining damage is still RETRYABLE.
    Wedged,
}

/// See [`PassExit`].
pub fn pass_exit(halted: bool, wedged_exit: bool) -> PassExit {
    if halted {
        PassExit::Cancelled
    } else if wedged_exit {
        PassExit::Wedged
    } else {
        PassExit::Continue
    }
}

// Severity for a run that stopped early: scored from the recorded damage (unreadable and
// retryable, never `NonTried`), with a non-zero pending count denying the Clean badge.
fn interrupted_severity(damaged_bytes: u64, pending_bytes: u64) -> crate::DamageSeverity {
    let measured = classify_damage(bad_sector_count(damaged_bytes, 0), 0.0);
    if measured == crate::DamageSeverity::Clean && pending_bytes > 0 {
        return crate::DamageSeverity::Cosmetic;
    }
    measured
}

// The severity of a run that stopped early: its unreadable, retryable and undecryptable bytes.
fn stopped_severity(
    halt: &crate::EngineHalt<'_>,
    unreadable_bytes: u64,
    pending_bytes: u64,
) -> crate::DamageSeverity {
    let damaged = unreadable_bytes
        .saturating_add(halt.retryable())
        .saturating_add(halt.blanked_bytes());
    interrupted_severity(damaged, pending_bytes)
}

// The loss figure for a run that stopped before the gate measured it: genuinely 0.0 only when
// nothing is unreadable or pending, else NaN (unmeasured), as single-pass reports it.
fn interrupted_lost_ms(unreadable_bytes: u64, pending_bytes: u64) -> f64 {
    if unreadable_bytes == 0 && pending_bytes == 0 {
        0.0
    } else {
        f64::NAN
    }
}

// A recovery is complete only when the abort-on-loss gate did NOT fire and the mapfile shows
// zero unreadable and zero pending bytes. `aborted_for_loss` is load-bearing on its own.
fn recovery_is_complete(aborted_for_loss: bool, unreadable_bytes: u64, pending_bytes: u64) -> bool {
    !aborted_for_loss && unreadable_bytes == 0 && pending_bytes == 0
}

// Milliseconds of main-title playback lost, at `title`'s [`title_bytes_per_sec`]. `title` must
// be the title `main_bad_bytes` was scoped to.
fn main_title_lost_ms(title: &libfreemkv::DiscTitle, main_bad_bytes: u64) -> f64 {
    lost_ms_in_title(title, main_bad_bytes)
}

/// The end-of-recovery loss figure, plus the reason it is unquantifiable when
/// it is. `None` means the number is trustworthy. Pure and separate from
/// [`recover`] deliberately, so it can be tested without a drive.
///
/// SCOPE — ALWAYS main-title-scoped, whatever the deliverable is: it derives its own byte count
/// from `title` + `bad_ranges` rather than accepting the ABORT GATE's count
/// ([`abort_lost_bytes`]), which is whole-disc for an ISO deliverable.
pub(crate) fn end_of_recovery_lost_ms(
    promotion_intact: bool,
    title: &libfreemkv::DiscTitle,
    bad_ranges: &[(u64, u64)],
) -> (f64, Option<&'static str>) {
    if !promotion_intact {
        // The damage record itself is incomplete, so nothing derived from it
        // can be trusted.
        return (
            f64::NAN,
            Some(
                "multipass_rip: damage record is incomplete after a failed \
                 promotion — treating loss as unquantifiable",
            ),
        );
    }
    // `loss_is_unscopable`'s `is_iso` answers the ABORT GATE's question ("can the
    // byte count be produced without extents?"). The question HERE never depends
    // on the deliverable: a main-title ms figure always needs title extents.
    const MS_IS_ALWAYS_TITLE_SCOPED: bool = false;
    if loss_is_unscopable(MS_IS_ALWAYS_TITLE_SCOPED, title, bad_ranges) {
        return (
            f64::NAN,
            Some(
                "multipass_rip: the disc reports no title extents, so in-title \
                 loss cannot be measured — treating loss as unquantifiable",
            ),
        );
    }
    let main_bad_bytes = libfreemkv::disc::bytes_bad_in_title(title, bad_ranges);
    (main_title_lost_ms(title, main_bad_bytes), None)
}

// The first title this rip delivers (for `MainMovie`, the one measured_titles measures). A
// selection resolving to nothing has none: `usize::MAX` is no index, so progress reports no
// main title rather than title 0.
pub(crate) fn progress_main_title(disc: &libfreemkv::Disc, job: &Job) -> Option<usize> {
    crate::resolve_selection(disc, &job.selection, &job.streams.audio, None)
        .unwrap_or_else(|review| review.candidates)
        .into_iter()
        .find(|&i| i < disc.titles.len())
        .or(Some(usize::MAX))
}

// The titles this rip delivers (`Job::selection`; a selection needing review: its candidates),
// whose damage the loop measures. Never empty: with none, the extent-less `empty` title makes
// any damage unmeasurable, not clean.
fn measured_titles<'a>(
    disc: &'a libfreemkv::Disc,
    job: &Job,
    empty: &'a libfreemkv::DiscTitle,
) -> Vec<&'a libfreemkv::DiscTitle> {
    let picked: Vec<_> = crate::resolve_selection(disc, &job.selection, &job.streams.audio, None)
        .unwrap_or_else(|review| review.candidates)
        .into_iter()
        .filter_map(|i| disc.titles.get(i))
        .collect();
    if picked.is_empty() {
        vec![empty]
    } else {
        picked
    }
}

#[cfg(test)]
thread_local! {
    // How often this thread read a mapfile to check the ripped titles.
    pub(crate) static TITLES_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

// The map at `map_path`, read to check the ripped titles; `None`: it cannot be read, which
// `sink` is told.
fn titles_map(map_path: &std::path::Path, sink: &dyn Sink) -> Option<Mapfile> {
    #[cfg(test)]
    TITLES_READS.with(|n| n.set(n.get() + 1));
    match Mapfile::load(map_path) {
        Ok(map) => Some(map),
        Err(e) => {
            tracing::warn!(target: "freemkv::disc", error = %e, "the mapfile could not be loaded to check the ripped titles");
            sink.log(
                Level::Error,
                &format!(
                    "the mapfile could not be loaded to check the ripped titles — not reported complete ({e})"
                ),
            );
            None
        }
    }
}

// Unread or damaged bytes of the ripped titles in the map at `map_path`; `None`: it cannot be
// read, which `sink` is told. A scope narrower than its titles must not hide what they miss.
pub(crate) fn titles_missing(
    disc: &libfreemkv::Disc,
    job: &Job,
    map_path: &std::path::Path,
    sink: &dyn Sink,
) -> Option<u64> {
    let map = titles_map(map_path, sink)?;
    let empty = libfreemkv::DiscTitle::empty();
    Some(missing_in(&map, &measured_titles(disc, job, &empty)))
}

// The unread or damaged bytes of `titles` in `map`, summed per title.
fn missing_in(map: &Mapfile, titles: &[&libfreemkv::DiscTitle]) -> u64 {
    let bad = map.ranges_with(&bad_sector_statuses());
    // A title with no extents cannot be placed: any recorded damage may be its own.
    let recorded = || {
        let damage = map.ranges_with(&crate::recovery::mapfile::damage_sector_statuses());
        damage.iter().map(|r| r.1).fold(0, u64::saturating_add)
    };
    let missing = titles.iter().map(|t| match t.extents.is_empty() {
        true => recorded(),
        false => libfreemkv::disc::bytes_bad_in_title(t, &bad),
    });
    missing.fold(0, u64::saturating_add)
}

// The bad sectors a scoped run is scored by, each counted once: those of status `own` in the
// scope its passes read, and what `titles` miss anywhere. All recorded damage counts for a
// title with no extents, and for a `whole` disc output.
fn scoped_bad_sectors(
    map: &Mapfile,
    asked: &[(u64, u64)],
    own: &[SectorStatus],
    titles: &[&libfreemkv::DiscTitle],
    whole: bool,
) -> u64 {
    let mut extents: Vec<(u64, u64)> = titles
        .iter()
        .flat_map(|t| &t.extents)
        .map(|e| {
            let (lba, sectors) = (u64::from(e.start_lba), u64::from(e.sector_count));
            (lba * SECTOR_BYTES, sectors * SECTOR_BYTES)
        })
        .collect();
    let bad = map.ranges_with(&bad_sector_statuses());
    let mut counted = intersect(&bad, &merge_byte_ranges(&mut extents));
    let within = crate::recovery::scope_of_pass(map, Some(asked)).unwrap_or_default();
    counted.extend(intersect(&map.ranges_with(own), &within));
    if whole || titles.iter().any(|t| t.extents.is_empty()) {
        counted.extend(map.ranges_with(&crate::recovery::mapfile::damage_sector_statuses()));
    }
    let bytes: u64 = merge_byte_ranges(&mut counted).iter().map(|r| r.1).sum();
    bytes.div_ceil(SECTOR_BYTES)
}

// [`measured_scope_bad`] over every measured title: `None` if any is unscopable. ISO scope is
// whole-disc (the same count for each title), so it is taken once, not summed.
fn titles_scope_bad(
    is_iso: bool,
    bad_ranges: &[(u64, u64)],
    titles: &[&libfreemkv::DiscTitle],
) -> Option<u64> {
    let mut total = 0u64;
    for t in titles {
        let bad = measured_scope_bad(is_iso, bad_ranges, t)?;
        total = if is_iso {
            bad
        } else {
            total.saturating_add(bad)
        };
    }
    Some(total)
}

// [`abort_lost_bytes`] over every measured title, with the same ISO rule as `titles_scope_bad`.
fn titles_abort_lost_bytes(
    is_iso: bool,
    titles: &[&libfreemkv::DiscTitle],
    bad_ranges: &[(u64, u64)],
) -> u64 {
    titles.iter().fold(0u64, |total, t| {
        let bad = abort_lost_bytes(is_iso, t, bad_ranges);
        if is_iso {
            bad
        } else {
            total.saturating_add(bad)
        }
    })
}

// [`end_of_recovery_lost_ms`] summed over every measured title; the first unquantifiable one
// makes the whole figure NaN.
fn titles_lost_ms(
    promotion_intact: bool,
    titles: &[&libfreemkv::DiscTitle],
    bad_ranges: &[(u64, u64)],
) -> (f64, Option<&'static str>) {
    let mut total = 0.0;
    for t in titles {
        let (ms, why) = end_of_recovery_lost_ms(promotion_intact, t, bad_ranges);
        if why.is_some() {
            return (ms, why);
        }
        total += ms;
    }
    (total, None)
}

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

/// What a front end does around the passes of a recovery: it owns the reader the passes
/// read, and may bring a lost transport back or un-wedge the drive before a patch pass.
/// The recovery's policy is data ([`MultipassOpts`]); [`ReaderHost`] is the host over a
/// plain reader.
pub trait PassHost {
    /// The sector source every pass reads. A host that recovers a lost transport may
    /// return a different (re-opened) drive afterwards.
    fn reader(&mut self) -> &mut dyn libfreemkv::SectorSource;

    /// Sweep attempt `attempt` failed on a transport fault `e` (a bridge crash): bring the
    /// drive back and return `true` to sweep again, resuming what the failed attempt wrote,
    /// while [`MultipassOpts::max_sweep_attempts`] allows. Default: `false`, the run fails
    /// with `e`.
    fn recover_transport(&mut self, _attempt: u32, _e: &libfreemkv::Error) -> bool {
        false
    }

    /// Patch pass `pass` (2 = the first patch pass) is about to read: the moment to
    /// un-wedge the drive. Default: nothing.
    fn before_patch(&mut self, _pass: u32) {}
}

/// A [`PassHost`] over a plain reader: one sweep attempt, nothing between passes.
pub struct ReaderHost<'a>(pub &'a mut dyn libfreemkv::SectorSource);

impl PassHost for ReaderHost<'_> {
    fn reader(&mut self) -> &mut dyn libfreemkv::SectorSource {
        &mut *self.0
    }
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

// A pass's reader that notes whether its last read failed with an OS error: the image and the
// mapfile fail with `IoError` too, and only this tells the drive's apart.
struct DriveReads<'a> {
    inner: &'a mut dyn libfreemkv::SectorSource,
    io_failed: bool,
}

impl DriveReads<'_> {
    fn noted(&mut self, r: crate::Result<usize>) -> crate::Result<usize> {
        self.io_failed = matches!(r, Err(libfreemkv::Error::IoError { .. }));
        r
    }
}

impl libfreemkv::SectorSource for DriveReads<'_> {
    fn capacity_sectors(&self) -> u32 {
        self.inner.capacity_sectors()
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> crate::Result<usize> {
        let r = self.inner.read_sectors(lba, count, buf, recovery);
        self.noted(r)
    }
    fn read_sectors_fua(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
        fua: bool,
    ) -> crate::Result<usize> {
        let r = self.inner.read_sectors_fua(lba, count, buf, recovery, fua);
        self.noted(r)
    }
    fn set_speed(&mut self, kbs: u16) {
        self.inner.set_speed(kbs)
    }
    fn set_unit_base(&mut self, lba: u32) {
        self.inner.set_unit_base(lba)
    }
    fn unmapped_stream_files(&self) -> &[libfreemkv::sector::bus_removal::UnmappedStreamFile] {
        self.inner.unmapped_stream_files()
    }
    fn random_access(&self) -> bool {
        self.inner.random_access()
    }
}

// Whether `e` is a transport fault of the drive. `io_failed`: its last read failed with an OS
// error; otherwise an `IoError` is the image's or the mapfile's.
fn is_drive_fault(e: &libfreemkv::Error, io_failed: bool) -> bool {
    e.is_scsi_transport_failure() && (io_failed || !matches!(e, libfreemkv::Error::IoError { .. }))
}

// Whether `e` says the output stopped taking data: its mapfile is not read or written again.
pub(crate) fn output_hung(e: &libfreemkv::Error) -> bool {
    use libfreemkv::Error as E;
    matches!(
        e,
        E::PipelineJoinTimeout | E::SyncTimeout | E::TimedOut { .. }
    )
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

// The single-pass recovery (`max_passes == 0`): one `copy` dispatch, or one sweep for a
// scoped pass or `resume_sweep: Some(false)`. No retry loop, no abort gate.
#[allow(clippy::too_many_arguments)]
fn single_pass(
    disc: &libfreemkv::Disc,
    reader: &mut dyn libfreemkv::SectorSource,
    iso_path: &std::path::Path,
    job: &Job,
    opts: &MultipassOpts,
    scope: Option<&[(u32, u32)]>,
    main_title: Option<usize>,
    sink: &dyn Sink,
    halt: &crate::EngineHalt<'_>,
) -> crate::Result<MultipassResult> {
    let bridge = ProgressBridge::new(sink);
    let copy_opts = CopyOptions {
        decrypt: pass_should_decrypt(job.raw),
        multipass: false,
        progress: Some(&bridge),
        halt: None,
        keys: job.keys.clone(),
    };
    let cr = match (scope, opts.resume_sweep) {
        // `copy` is the iso:// path: it resumes what the mapfile allows.
        (None, None | Some(true)) => {
            crate::recovery::copy_titled(disc, reader, iso_path, &copy_opts, halt, main_title)?
        }
        // A scoped pass resumes its own staging; `Some(false)` reads everything again.
        (scope, resume) => {
            let sweep_opts = SweepOptions {
                decrypt: copy_opts.decrypt,
                // With no map there is nothing to resume; a failed stat must not say so.
                resume: resume.unwrap_or(true)
                    && disc
                        .mapfile_for(iso_path)
                        .try_exists()
                        .map_err(libfreemkv::Error::from)?,
                batch_sectors: None,
                skip_on_error: false,
                progress: copy_opts.progress,
                halt: copy_opts.halt.clone(),
                keys: copy_opts.keys.clone(),
            };
            let scope = scope.map(crate::recovery::sector_scope_to_bytes);
            crate::recovery::sweep_titled(
                disc,
                reader,
                iso_path,
                &sweep_opts,
                scope,
                halt,
                main_title,
            )?
        }
    };
    // Clean is a claim about the DISC, not the plan. `bytes_pending` is safe here (unlike
    // the aggregate `bad_sector_count` forbids): every un-halted route has read all it
    // covers (the disc, or its scope), so what is pending is retryable damage.
    let covered = bad_sector_count(cr.bytes_unreadable, cr.bytes_pending);
    // A stopped pass is not complete whatever its map says, and its output may hang.
    let map = match scope {
        Some(_) if !cr.halted => titles_map(&disc.mapfile_for(iso_path), sink),
        _ => None,
    };
    let (titles_read, bad_sectors) = match (scope, map) {
        (None, _) => (true, covered),
        (Some(_), None) => (false, covered.max(1)),
        (Some(asked), Some(map)) => {
            let empty = libfreemkv::DiscTitle::empty();
            let titles = measured_titles(disc, job, &empty);
            let asked = crate::recovery::sector_scope_to_bytes(asked);
            let own = bad_sector_statuses();
            let bad = scoped_bad_sectors(&map, &asked, &own, &titles, false);
            (missing_in(&map, &titles) == 0, bad.max(covered))
        }
    };
    // Undecryptable units are damage to score, though no pass can recover them.
    let bad_sectors = bad_sectors.saturating_add(halt.blanked_bytes() / SECTOR_BYTES);
    Ok(MultipassResult {
        unreadable_bytes: cr.bytes_unreadable,
        pending_bytes: cr.bytes_pending,
        good_bytes: cr.bytes_good,
        // Single-pass never runs the end-of-recovery loss gate, so a flat
        // 0.0 would falsely claim "no playback lost" beside real damage.
        // NaN marks it unquantified — except zero bad sectors, genuinely 0.0.
        main_lost_ms: if bad_sectors == 0 { 0.0 } else { f64::NAN },
        // Un-halted, all it covers was read: what is pending is retryable damage.
        lost_bytes: cr.bytes_unreadable
            + match cr.halted {
                true => halt.retryable(),
                false => cr.bytes_pending,
            },
        // Severity comes from the SECTOR count, which single-pass knows.
        // NaN would wrongly escalate to Serious via `classify_damage`'s
        // fail-safe (right for the abort gate; single-pass has none).
        severity: if cr.halted {
            stopped_severity(halt, cr.bytes_unreadable, cr.bytes_pending)
        } else {
            classify_damage(bad_sectors, 0.0)
        },
        passes: 1,
        aborted_for_loss: false,
        halted: cr.halted,
        // Single-pass has no patch stage, so no transport-fault exit to
        // report: `recovery::copy` aborts the pass on a bridge crash
        // rather than continuing past it.
        wedged: false,
        complete: cr.complete && titles_read,
    })
}

#[cfg(test)]
#[path = "multipass_tests.rs"]
mod tests;
