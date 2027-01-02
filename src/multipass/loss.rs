//! Loss arithmetic: lost bytes into lost time, the abort-on-loss verdict and damage severity.

use super::SECTOR_BYTES;
use super::titles::{titles_abort_lost_bytes, titles_lost_ms};
#[cfg(doc)]
use super::{MultipassOpts, decisions::measured_scope_bad, recover};
use crate::recovery::mapfile::MapStats;

/// Milliseconds per second — the byte-loss→time conversion base.
const MILLIS_PER_SEC: f64 = 1000.0;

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
pub(crate) fn lost_ms_in_title(title: &libfreemkv::DiscTitle, bad_bytes: u64) -> f64 {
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

// Bad bytes in sectors, as `classify_damage` scores. Rounds up: a sector with any bad byte is bad.
// `retryable_bytes` must be RETRYABLE, never `bytes_pending` (which also counts un-attempted
// `NonTried`).
pub(super) fn bad_sector_count(unreadable_bytes: u64, retryable_bytes: u64) -> u64 {
    unreadable_bytes
        .saturating_add(retryable_bytes)
        .div_ceil(SECTOR_BYTES)
}

// `bad_sector_count` for the FINAL verdict, taken from the mapfile's own split so the caller
// cannot pick the field that folds in un-attempted disc (`bytes_pending`).
pub(super) fn end_of_recovery_bad_sectors(stats: &MapStats) -> u64 {
    bad_sector_count(stats.bytes_unreadable, stats.bytes_retryable)
}

// Severity for a run that stopped early: scored from the recorded damage (unreadable and
// retryable, never `NonTried`), with a non-zero pending count denying the Clean badge.
pub(super) fn interrupted_severity(
    damaged_bytes: u64,
    pending_bytes: u64,
) -> crate::DamageSeverity {
    let measured = classify_damage(bad_sector_count(damaged_bytes, 0), 0.0);
    if measured == crate::DamageSeverity::Clean && pending_bytes > 0 {
        return crate::DamageSeverity::Cosmetic;
    }
    measured
}

// The severity of a run that stopped early: its unreadable, retryable and undecryptable bytes.
pub(super) fn stopped_severity(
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
pub(super) fn interrupted_lost_ms(unreadable_bytes: u64, pending_bytes: u64) -> f64 {
    if unreadable_bytes == 0 && pending_bytes == 0 {
        0.0
    } else {
        f64::NAN
    }
}

// A recovery is complete only when the abort-on-loss gate did NOT fire and the mapfile shows
// zero unreadable and zero pending bytes. `aborted_for_loss` is load-bearing on its own.
pub(super) fn recovery_is_complete(
    aborted_for_loss: bool,
    unreadable_bytes: u64,
    pending_bytes: u64,
) -> bool {
    !aborted_for_loss && unreadable_bytes == 0 && pending_bytes == 0
}

// Milliseconds of main-title playback lost, at `title`'s [`title_bytes_per_sec`]. `title` must
// be the title `main_bad_bytes` was scoped to.
pub(super) fn main_title_lost_ms(title: &libfreemkv::DiscTitle, main_bad_bytes: u64) -> f64 {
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
