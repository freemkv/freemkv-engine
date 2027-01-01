//! The handler tiers of a patch pass, and the flat-pool scheduler's knobs.

use super::super::section_recover::{
    Bisect, CachePrime, Direction, Jump, Linear, Oscillate, ReadParams, SectionHandler, SpeedPref,
    SpeedSweep, TimeoutPref,
};
use super::PATCH_TIERS;
#[cfg(test)]
use super::knob_override;

// Build the handler chain for one breadth-first tier (0 fast scouts, 1 slow-deep, 2 marginal
// specialists). The scorecard re-orders WITHIN a tier.
pub(super) fn build_tier_handlers(tier: usize) -> Vec<Box<dyn SectionHandler>> {
    match tier {
        // Tier 0 — fast scouts. Bisect leads by default (probing a range's
        // MIDDLE finds a readable island in one read); Jump blows through large
        // dead runs; the fast linear sweeps mop up. The scorecard re-orders.
        0 => vec![
            Box::new(Bisect {
                params: ReadParams::fast(),
            }),
            Box::new(Jump {
                params: ReadParams::fast(),
            }),
            Box::new(Linear {
                direction: Direction::Reverse,
                params: ReadParams::fast(),
            }),
            Box::new(Linear {
                direction: Direction::Forward,
                params: ReadParams::fast(),
            }),
        ],
        // Tier 1 — slow deep recovery on the small residue tier 0 leaves.
        1 => vec![
            Box::new(Linear {
                direction: Direction::Reverse,
                params: ReadParams::deep(),
            }),
            Box::new(Linear {
                direction: Direction::Forward,
                params: ReadParams::deep(),
            }),
        ],
        // Tier 2 — marginal specialists, run only on the hardened residual tiers
        // 0-1 leave; each targets one failure mode and self-deprioritises via the
        // scorecard if it doesn't fit this disc. Reads are wedge-safe; additive.
        _ => {
            // Slower spindle (more servo dwell + ECC integration per sector).
            let min_deep = ReadParams {
                speed: SpeedPref::Min,
                fua: false,
                timeout: TimeoutPref::Deep,
            };
            // Cache-bypass physical re-read (stochastic marginal sectors).
            let fua_deep = ReadParams {
                speed: SpeedPref::Max,
                fua: true,
                timeout: TimeoutPref::Deep,
            };
            // Both levers for the hardest sectors (min spindle AND cache-bypass).
            let slow_fua = ReadParams {
                speed: SpeedPref::Min,
                fua: true,
                timeout: TimeoutPref::Deep,
            };
            vec![
                // Slow spin: Linear fwd + rev at min speed.
                Box::new(Linear {
                    direction: Direction::Reverse,
                    params: min_deep,
                }),
                Box::new(Linear {
                    direction: Direction::Forward,
                    params: min_deep,
                }),
                // FUA retry: Linear fwd + rev + Bisect under FUA (multiple physical
                // attempts per marginal sector).
                Box::new(Linear {
                    direction: Direction::Forward,
                    params: fua_deep,
                }),
                Box::new(Linear {
                    direction: Direction::Reverse,
                    params: fua_deep,
                }),
                Box::new(Bisect { params: fua_deep }),
                // Slow + FUA: the hardest sector — min speed AND FUA.
                Box::new(Linear {
                    direction: Direction::Forward,
                    params: slow_fua,
                }),
                // CachePrime: warm the channel on the preceding good run first.
                Box::new(CachePrime {
                    params: ReadParams::deep(),
                }),
                // Oscillate: alternate approach direction, at max and at min.
                Box::new(Oscillate {
                    params: ReadParams::deep(),
                }),
                Box::new(Oscillate { params: min_deep }),
                // SpeedSweep: per-sector Max→Min speed search.
                Box::new(SpeedSweep {
                    params: ReadParams::deep(),
                }),
            ]
        }
    }
}

// The FLAT handler pool — every technique from all tiers in ONE chain (data-driven bandit, no
// tier gate). Enabled by `FREEMKV_PATCH_FLAT` (see `patch_flat_mode`).
pub(super) fn build_flat_pool() -> Vec<Box<dyn SectionHandler>> {
    let mut pool = Vec::new();
    for tier in 0..PATCH_TIERS {
        pool.extend(build_tier_handlers(tier));
    }
    pool
}

// The scheduler knobs, as pure functions of the raw env value: lets tests pin parsing without
// WRITING to the process environment.
pub(super) fn flat_mode_from_value(v: Option<&str>) -> bool {
    matches!(v, Some(v) if !v.is_empty() && v != "0")
}

// See [`flat_mode_from_value`]. Default 12 s, floored at 1. Deliberately NOT
// ceilinged; the absurd end is handled in [`handler_deadline`], which
// saturates instead of panicking.
pub(super) fn flat_budget_from_value(v: Option<&str>) -> u64 {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(12)
        .max(1)
}

/// Set the flat-mode knob for the current thread; `None` restores the env-based
/// value. Test-only.
#[cfg(test)]
pub(super) fn flat_mode_override(v: Option<bool>) {
    knob_override::FLAT_MODE.with(|c| c.set(v));
}

/// Set the per-handler budget for the current thread; `None` restores the
/// env-based value. Test-only.
#[cfg(test)]
pub(super) fn flat_budget_override(v: Option<u64>) {
    knob_override::FLAT_BUDGET.with(|c| c.set(v));
}

/// True when the flat-pool bandit scheduler is requested (`FREEMKV_PATCH_FLAT`
/// set to anything but empty / `0`). Default (unset) keeps the tier ladder.
pub(super) fn patch_flat_mode() -> bool {
    #[cfg(test)]
    if let Some(v) = knob_override::FLAT_MODE.with(|c| c.get()) {
        return v;
    }
    flat_mode_from_value(std::env::var("FREEMKV_PATCH_FLAT").ok().as_deref())
}

// The deadline `budget_secs` seconds from `now`, saturating instead of panicking on an
// unbounded env-sourced value.
pub(super) fn handler_deadline(now: std::time::Instant, budget_secs: u64) -> std::time::Instant {
    let mut secs = budget_secs;
    loop {
        if let Some(t) = now.checked_add(std::time::Duration::from_secs(secs)) {
            return t;
        }
        // Halve until it fits. Terminates: `secs == 0` always fits.
        secs /= 2;
    }
}

/// Short per-handler EXPLORE budget for the flat bandit (seconds). Keeps any
/// one handler from hogging a range. `FREEMKV_PATCH_FLAT_BUDGET` overrides;
/// default 12 s, floored at 1.
pub(super) fn flat_handler_budget_secs() -> u64 {
    #[cfg(test)]
    if let Some(v) = knob_override::FLAT_BUDGET.with(|c| c.get()) {
        return v;
    }
    flat_budget_from_value(std::env::var("FREEMKV_PATCH_FLAT_BUDGET").ok().as_deref())
}
