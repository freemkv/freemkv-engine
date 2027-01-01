//! Movies/TV library layout below a kind's root. Roots, disc images and moving stay with
//! each front end; this is pure path logic shared by the server mover and the desktop.

use super::{MediaKind, MediaMetadata, SAFE_FALLBACK, named_segment, sanitize_display};
use std::path::PathBuf;

// The title as a segment; one with no ASCII letter or digit is told apart by its TMDB id.
fn title_segment(meta: &MediaMetadata) -> Option<String> {
    named_segment(&meta.title)
        .or_else(|| (meta.tmdb_id > 0).then(|| format!("{SAFE_FALLBACK} tmdb-{}", meta.tmdb_id)))
}

// A whole name without periods or spaces at its end, which Windows and SMB clients cannot use.
// Never empty: a sanitized name starts with another character.
fn without_end_period(mut name: String) -> String {
    let len = name.trim_end_matches(['.', ' ']).len();
    name.truncate(len);
    name
}

fn with_year(title: String, year: u16) -> String {
    match year {
        0 => without_end_period(title),
        year => format!("{title} ({year})"),
    }
}

// `leaf` split before a plain, short extension (ASCII letters and digits); else all stem.
fn split_extension(leaf: &str) -> (&str, Option<&str>) {
    match leaf.rsplit_once('.') {
        Some((stem, ext))
            if (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (stem, Some(ext))
        }
        _ => (leaf, None),
    }
}

/// `Title (Year)`, sanitized; the year only when known, and never a period at the end.
/// Movie and show folders use it.
/// A title with no ASCII letter or digit is `untitled tmdb-<id>`, or plain `untitled` without an
/// id ([`relative_path`] then names a film by its leaf).
pub fn title_with_year(meta: &MediaMetadata) -> String {
    let title = title_segment(meta).unwrap_or_else(|| SAFE_FALLBACK.to_string());
    with_year(title, meta.year)
}

/// Where `leaf` goes under its kind's root:
/// - TV: `Show (Year)/Season NN/leaf` (season 1 when unknown);
/// - Movie, or kind unknown: `Title (Year)/Title (Year).ext`, keeping `leaf`'s extension
///   when it is plain ASCII letters and digits, at most 8 (`mkv` otherwise);
/// - no title: `leaf` alone.
///
/// Every segment is [`sanitize_display`]ed (the root is never left, an extension never cut).
/// A film title without ASCII letters or digits and no TMDB id takes `leaf`'s name.
pub fn relative_path(meta: &MediaMetadata, leaf: &str) -> PathBuf {
    let (stem, ext) = split_extension(leaf);
    let safe_leaf = match ext {
        Some(ext) => format!("{}.{ext}", sanitize_display(stem)),
        None => without_end_period(sanitize_display(leaf)),
    };
    if meta.title.trim().is_empty() {
        return PathBuf::from(safe_leaf);
    }
    match meta.kind {
        Some(MediaKind::Tv) => {
            let season = format!("Season {:02}", meta.season.unwrap_or(1));
            [title_with_year(meta), season, safe_leaf].iter().collect()
        }
        Some(MediaKind::Movie) | None => {
            let title = title_segment(meta)
                .or_else(|| named_segment(stem))
                .unwrap_or_else(|| SAFE_FALLBACK.to_string());
            let folder = with_year(title, meta.year);
            let file = format!("{folder}.{}", ext.unwrap_or("mkv"));
            PathBuf::from(folder).join(file)
        }
    }
}
