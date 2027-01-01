//! A pass's scope: which byte ranges of the disc it works on, and the title its progress
//! reports.

use super::mapfile;

/// `(lba, sectors)` ranges as the mapfile's `(pos, size)` byte ranges.
pub(crate) fn sector_scope_to_bytes(scope: &[(u32, u32)]) -> Vec<(u64, u64)> {
    scope
        .iter()
        .map(|&(l, n)| (l as u64 * 2048, n as u64 * 2048))
        .collect()
}

// The byte ranges a pass over `map` works on: the map's own scope, else the scope the run
// asked for (a staging over a partly swept whole-disc image), else `None`, the whole disc.
pub(crate) fn scope_of_pass(
    map: &mapfile::Mapfile,
    asked: Option<&[(u64, u64)]>,
) -> Option<Vec<(u64, u64)>> {
    match map.scope() {
        Some(own) => Some(own.to_vec()),
        None => asked.map(|a| mapfile::merge_byte_ranges(&mut a.to_vec())),
    }
}

// The byte ranges a sweep over `map` covers: what the run asked for with what was staged before,
// or `None`, the whole disc. (A patch works inside the map's own scope: `scope_of_pass`.)
pub(crate) fn sweep_scope(
    map: &mapfile::Mapfile,
    asked: Option<&[(u64, u64)]>,
) -> Option<Vec<(u64, u64)>> {
    let mut all = asked?.to_vec();
    all.extend_from_slice(map.scope().unwrap_or(&[]));
    Some(mapfile::merge_byte_ranges(&mut all))
}

// The damage and unread bytes of `map` outside [`scope_of_pass`]: not that pass's work, so in
// none of its figures (see `MapStats::less`).
pub(crate) fn outside_scope(
    map: &mapfile::Mapfile,
    asked: Option<&[(u64, u64)]>,
) -> mapfile::MapStats {
    use mapfile::SectorStatus as S;
    let Some(scope) = scope_of_pass(map, asked) else {
        return mapfile::MapStats::default();
    };
    let len = |ranges: &[(u64, u64)]| ranges.iter().map(|r| r.1).sum::<u64>();
    let outside = |statuses: &[S]| {
        let all = map.ranges_with(statuses);
        len(&all) - len(&mapfile::intersect(&all, &scope))
    };
    // A scoped map's own stats already leave its unread rest out.
    let bytes_nontried = match map.scope() {
        Some(_) => 0,
        None => outside(&[S::NonTried]),
    };
    let bytes_retryable = outside(&[S::NonTrimmed, S::NonScraped]);
    mapfile::MapStats {
        bytes_unreadable: outside(&[S::Unreadable]),
        bytes_pending: bytes_nontried + bytes_retryable,
        bytes_nontried,
        bytes_retryable,
        ..Default::default()
    }
}

// The title a pass's progress reports as the main one: `main_title` (an index into
// `disc.titles`, the first title the run delivers), else title 0.
pub(crate) fn progress_title(
    disc: &libfreemkv::Disc,
    main_title: Option<usize>,
) -> Option<&libfreemkv::DiscTitle> {
    match main_title {
        Some(i) => disc.titles.get(i),
        None => disc.titles.first(),
    }
}

// What a pass reports: `work` is the `(done, total)` of its own bar, `s` the map's counts, and
// `damage` what [`super::patch::title_damage`] finds in `title`.
pub(super) fn pass_progress(
    kind: libfreemkv::progress::PassKind,
    (work_done, work_total): (u64, u64),
    s: &mapfile::MapStats,
    bytes_total_disc: u64,
    title: Option<&libfreemkv::DiscTitle>,
    (bytes_bad_in_main_title, located): (u64, libfreemkv::progress::LocatedProgress),
) -> libfreemkv::progress::PassProgress {
    libfreemkv::progress::PassProgress {
        kind,
        work_done,
        work_total,
        bytes_good_total: s.bytes_good,
        bytes_unreadable_total: s.bytes_unreadable,
        bytes_pending_total: s.bytes_pending,
        bytes_retryable_total: s.bytes_retryable,
        bytes_total_disc,
        disc_duration_secs: title.map(|t| t.duration_secs),
        bytes_bad_in_main_title,
        main_title_duration_secs: title.map(|t| t.duration_secs),
        main_title_size_bytes: title.map(|t| t.size_bytes),
        located,
    }
}
