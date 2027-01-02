//! A patch pass's state: what it starts from, each range's still-bad set, the loop's counters
//! and the outcome built from them.

use libfreemkv::error::Result;

use super::super::PatchOutcome;
use super::super::mapfile::{self, MapEntry, MapStats, Mapfile, range_bytes};
use super::PatchSummary;

// Phase A pre-snapshot: the fields the patch loop needs after the live
// `Mapfile` moves into the consumer thread (`map` is the object loaded).
pub(in crate::recovery) struct InitialState {
    pub map: Mapfile,
    pub stats: MapStats,
    pub total_bytes: u64,
    pub bad_ranges: Vec<(u64, u64)>,
    /// All damage in the map's scope; the pass narrows it to its own work.
    pub damage_total: u64,
    pub is_regular: bool,
}

pub(in crate::recovery) fn compute_initial_state(
    path: &std::path::Path,
    mapfile_path: &std::path::Path,
) -> Result<InitialState> {
    let map = Mapfile::load(mapfile_path)?;
    // Retry passes act on NonTrimmed/NonScraped/Unreadable (a failed sector gets
    // a fresh shot next pass); NonTried is excluded since a preceding sweep pass
    // covers it. Not reversed for `opts.reverse`: `PatchCtx::run` sorts this list.
    let mut bad_ranges = map.ranges_with(&mapfile::damage_sector_statuses());
    if let Some(scope) = map.scope() {
        bad_ranges = mapfile::intersect(&bad_ranges, scope);
    }
    // Fail safe when metadata is indeterminate: assume a regular file, so a short image is
    // still refused. `/dev/null` and pipes map to `false`; only a genuine metadata error
    // hits the default.
    let is_regular = super::super::output_is_regular(std::fs::metadata(path));
    Ok(InitialState {
        stats: map.stats(),
        total_bytes: map.total_size(),
        map,
        damage_total: range_bytes(&bad_ranges),
        bad_ranges,
        is_regular,
    })
}

// The still-bad `[pos, len)` sub-ranges of one bad section (byte offsets,
// multiples of 2048), sorted and non-overlapping. Each recovery phase calls
// [`SubRanges::remove`] to shrink the set; whatever remains is NonTrimmed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::recovery) struct SubRanges {
    /// (pos, len) pairs, sorted by pos, non-overlapping, all non-zero len.
    ranges: Vec<(u64, u64)>,
}

impl SubRanges {
    /// One whole bad section.
    pub(in crate::recovery) fn from_section(pos: u64, len: u64) -> Self {
        let ranges = if len == 0 {
            Vec::new()
        } else {
            vec![(pos, len)]
        };
        Self { ranges }
    }

    pub(in crate::recovery) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Total still-bad bytes across all sub-ranges.
    pub(in crate::recovery) fn total_len(&self) -> u64 {
        range_bytes(&self.ranges)
    }

    pub(in crate::recovery) fn ranges(&self) -> &[(u64, u64)] {
        &self.ranges
    }

    /// Whether the byte at `pos` is still bad.
    pub(in crate::recovery) fn contains(&self, pos: u64) -> bool {
        self.ranges.iter().any(|&(p, n)| pos >= p && pos - p < n)
    }

    /// Remove the recovered byte-range `[pos, pos+len)` from the bad set,
    /// splitting any sub-range it bisects and trimming any it overlaps. A
    /// range fully covered is dropped; a removal landing in a gap is a no-op.
    pub(in crate::recovery) fn remove(&mut self, pos: u64, len: u64) {
        if len == 0 {
            return;
        }
        self.ranges = mapfile::subtract(&self.ranges, &[(pos, len)]);
    }
}

// Pre-loop diagnostic dump: emits `patch.mapfile.snapshot` plus the
// first/last 10 entries (info + per-entry debug). Pure logging, no state
// mutation. Operators grep the `patch.mapfile.*` phases.
pub(in crate::recovery) fn log_patch_start_snapshot(
    initial_entries: &[MapEntry],
    initial_stats: &MapStats,
    bytes_good_before: u64,
) {
    tracing::info!(
        target: "freemkv::disc",
        phase = "patch.mapfile.snapshot",
        total_entries = initial_entries.len(),
        bytes_good_before,
        bytes_retryable = initial_stats.bytes_retryable,
        bytes_unreadable = initial_stats.bytes_unreadable,
        bytes_nontried = initial_stats.bytes_nontried,
        "Mapfile state snapshot at patch start"
    );

    let n = initial_entries.len();
    if n > 0 {
        log_entries("start", "First", &initial_entries[..n.min(10)]);
    }
    if n > 10 {
        log_entries("end", "Last", &initial_entries[n - 10..]);
    }
}

fn log_entries(end: &str, which: &str, entries: &[MapEntry]) {
    tracing::info!(
        target: "freemkv::disc",
        phase = format!("patch.mapfile.entries.{end}"),
        num_to_log = entries.len(),
        "{which} 10 entries"
    );
    for entry in entries {
        tracing::debug!(
            target: "freemkv::disc",
            phase = format!("patch.mapfile.entry.{end}"),
            pos_hex = format!("0x{:09x}", entry.pos),
            size_mb = entry.size as f64 / 1_048_576.0,
            status_char = %entry.status.to_char(),
            "Mapfile entry"
        );
    }
}

// Bundles final mapfile stats + accumulated loop counters into the public
// `PatchOutcome` the caller consumes, also emitting the post-loop tracing
// (`patch.iso_size.end`, `patch.done`).
pub(in crate::recovery) fn build_outcome(
    state: &PatchLoopState,
    summary: &PatchSummary,
    path: &std::path::Path,
    total_bytes: u64,
    num_ranges: usize,
    wedged_threshold: u64,
) -> PatchOutcome {
    let stats = summary.stats.less(&state.outside);
    let bytes_recovered = stats.bytes_good.saturating_sub(state.bytes_good_before);

    // Not after a Stop: asking a hung output for its size would hold it up.
    if !state.halted
        && let Ok(metadata) = std::fs::metadata(path)
    {
        tracing::info!(
            target: "freemkv::disc",
            phase = "patch.iso_size.end",
            iso_bytes = metadata.len(),
            bytes_recovered,
            "ISO file size at patch end"
        );
    }

    tracing::info!(
        target: "freemkv::disc",
        phase = "patch.done",
        wedged_exit = state.wedged_exit,
        halted = state.halted,
        bytes_recovered,
        final_bytes_good = stats.bytes_good,
        final_bytes_unreadable = stats.bytes_unreadable,
        final_bytes_pending = stats.bytes_pending,
        total_ranges_processed = num_ranges,
        "patch returning"
    );

    PatchOutcome {
        bytes_total: total_bytes,
        bytes_good: stats.bytes_good,
        bytes_unreadable: stats.bytes_unreadable,
        bytes_pending: stats.bytes_pending,
        bytes_recovered_this_pass: bytes_recovered,
        halted: state.halted,
        wedged_exit: state.wedged_exit,
        wedged_threshold,
    }
}

// Per-pass loop state inside `recovery::patch`, on the producer thread.
pub(in crate::recovery) struct PatchLoopState {
    // How the pass ended.
    pub halted: bool,
    pub wedged_exit: bool,
    // Snapshot at construction — these stay constant for the whole pass.
    pub bytes_good_before: u64,
    pub initial_batch: u16,
    pub work_total: u64,
    // Damage bytes left out of `work_total` (outside the scope, or an unsettled rename undo's).
    pub skipped: u64,
    // Damage and unread bytes outside the pass's scope: in none of its figures.
    pub outside: MapStats,
}

impl PatchLoopState {
    pub(in crate::recovery) fn new(
        bytes_good_before: u64,
        initial_batch: u16,
        work_total: u64,
    ) -> Self {
        Self {
            halted: false,
            wedged_exit: false,
            bytes_good_before,
            initial_batch,
            work_total,
            skipped: 0,
            outside: MapStats::default(),
        }
    }
}

// Why [`PatchCtx::recover_section`] returned. [`PatchCtx::run`] advances to
// the next bad range on `Completed`, and ends the whole pass only on
// `Halted` or `TransportFault` (matching `state.*` flag already set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::recovery) enum RegionOutcome {
    /// Section drained: recovered what was readable, left the rest NonTrimmed.
    Completed,
    /// Halt requested (the halt token, also checked at each progress report).
    /// `state.halted` is set.
    Halted,
    /// USB-bridge transport fault: a dead bus, not a bad sector.
    /// `state.wedged_exit` is set.
    TransportFault,
}
