//! The titles a rip delivers, and the damage measured over them.

use super::loss::{abort_lost_bytes, end_of_recovery_lost_ms, loss_is_unscopable};
use super::{SECTOR_BYTES, bad_sector_statuses};
use crate::job::Job;
use crate::recovery::mapfile::{Mapfile, SectorStatus, intersect, merge_byte_ranges, range_bytes};
use crate::sink::{Level, Sink};
use std::sync::LazyLock;

// The first title this rip delivers (for `MainMovie`, the one measured_titles measures). A
// selection resolving to nothing has none: `usize::MAX` is no index, so progress reports no
// main title rather than title 0.
pub(crate) fn progress_main_title(disc: &libfreemkv::Disc, job: &Job) -> Option<usize> {
    Some(picked(disc, job).first().map_or(usize::MAX, |&(i, _)| i))
}

// The titles this rip delivers (`Job::selection`; a selection needing review: its candidates),
// with their indices.
fn picked<'a>(disc: &'a libfreemkv::Disc, job: &Job) -> Vec<(usize, &'a libfreemkv::DiscTitle)> {
    crate::resolve_selection(disc, &job.selection, &job.streams.audio, None)
        .unwrap_or_else(|review| review.candidates)
        .into_iter()
        .filter_map(|i| Some((i, disc.titles.get(i)?)))
        .collect()
}

// The titles whose damage the loop measures: those the rip delivers. Never empty: with none, an
// extent-less title makes any damage unmeasurable, not clean.
pub(super) fn measured_titles<'a>(
    disc: &'a libfreemkv::Disc,
    job: &Job,
) -> Vec<&'a libfreemkv::DiscTitle> {
    static EMPTY: LazyLock<libfreemkv::DiscTitle> = LazyLock::new(libfreemkv::DiscTitle::empty);
    let titles: Vec<_> = picked(disc, job).into_iter().map(|(_, t)| t).collect();
    if titles.is_empty() {
        vec![&EMPTY]
    } else {
        titles
    }
}

#[cfg(test)]
thread_local! {
    // How often this thread read a mapfile to check the ripped titles.
    pub(crate) static TITLES_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

// The map at `map_path`, read to check the ripped titles; `None`: it cannot be read, which
// `sink` is told.
pub(super) fn titles_map(map_path: &std::path::Path, sink: &dyn Sink) -> Option<Mapfile> {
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
    Some(missing_in(&map, &measured_titles(disc, job)))
}

// The unread or damaged bytes of `titles` in `map`, summed per title.
pub(super) fn missing_in(map: &Mapfile, titles: &[&libfreemkv::DiscTitle]) -> u64 {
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
pub(super) fn scoped_bad_sectors(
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
    let bytes = range_bytes(&merge_byte_ranges(&mut counted));
    bytes.div_ceil(SECTOR_BYTES)
}

// The convergence check's bad bytes of the muxable scope: [`titles_abort_lost_bytes`], or `None`
// (unmeasured, never converges) when any title is [`loss_is_unscopable`], whose count reads a
// false 0. Damage outside a title with no extents then also earns passes: fail-safe, and bounded
// by the loop's no-progress stop.
pub(super) fn titles_scope_bad(
    is_iso: bool,
    bad_ranges: &[(u64, u64)],
    titles: &[&libfreemkv::DiscTitle],
) -> Option<u64> {
    let unscopable = titles
        .iter()
        .any(|t| loss_is_unscopable(is_iso, t, bad_ranges));
    (!unscopable).then(|| titles_abort_lost_bytes(is_iso, titles, bad_ranges))
}

// [`abort_lost_bytes`] over every measured title. ISO scope is whole-disc (the same count for
// each title), so it is taken once, not summed.
pub(super) fn titles_abort_lost_bytes(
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

// [`end_of_recovery_lost_ms`] summed over every measured title: NaN once one is NaN.
pub(super) fn titles_lost_ms(titles: &[&libfreemkv::DiscTitle], bad_ranges: &[(u64, u64)]) -> f64 {
    titles
        .iter()
        .map(|t| end_of_recovery_lost_ms(t, bad_ranges))
        .fold(0.0, |total, ms| total + ms)
}
