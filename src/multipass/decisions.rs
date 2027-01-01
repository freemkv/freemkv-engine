//! Pure pass decisions: the pass plan, convergence, exhaustion, promotion and pass exits.

use super::loss::{abort_lost_bytes, loss_is_unscopable};
#[cfg(doc)]
use super::multipass_rip;
use crate::recovery::mapfile::SectorStatus;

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

// Whether a recovery pass decrypts in place, given the job's `raw` flag. Named so the
// `!job.raw` policy reads as a decision, not a stray `!`.
pub(crate) fn pass_should_decrypt(raw: bool) -> bool {
    !raw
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
