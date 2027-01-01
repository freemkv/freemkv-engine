//! The image file beside its mapfile: its length, cutting and output kind, and whether it
//! holds the whole disc or the titles asked for.

use libfreemkv::error::{Error, Result};

use super::{mapfile, names, patch};

// What the output image's length is, for a resume decision. `NotFound` is the ONE error meaning
// "no file yet"; every other error must propagate rather than be treated as zero.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IsoLen {
    /// The file is genuinely absent.
    Missing,
    /// The file exists and is this many bytes long.
    Len(u64),
}

pub(crate) fn iso_len_from_metadata(m: std::io::Result<std::fs::Metadata>) -> Result<IsoLen> {
    match m {
        Ok(md) => Ok(IsoLen::Len(md.len())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(IsoLen::Missing),
        Err(e) => Err(Error::from(e)),
    }
}

// The image a mapfile describes, measured against the length it should be — ONE definition
// shared by `copy`, `sweep` AND `patch` so the "is this image trustworthy" check can't drift
// between call sites.
pub(crate) struct ImageState {
    // Length on disk; a missing file reports 0 (self-heals the same as empty).
    pub(crate) len: u64,
    /// Length the mapfile says the image should be.
    pub(crate) want: u64,
}

impl ImageState {
    // Short of what the mapfile describes — trusting it would invent
    // recovered data that was never actually read.
    pub(crate) fn is_short(&self) -> bool {
        self.len < self.want
    }
}

// Measure `path` against the length a mapfile expects of it. A stat failure other than "not
// found" is an error, never silently 0.
// A device has no length to measure (it stats as 0): it holds what was written to it.
pub(crate) fn image_state(path: &std::path::Path, want: u64) -> Result<ImageState> {
    let meta = std::fs::metadata(path);
    if meta.as_ref().is_ok_and(|m| !m.is_file()) {
        return Ok(ImageState { len: want, want });
    }
    let len = match iso_len_from_metadata(meta)? {
        IsoLen::Missing => 0,
        IsoLen::Len(n) => n,
    };
    Ok(ImageState { len, want })
}

// Cut a regular image to the `want` bytes its mapfile describes: anything past them is another
// image's. A shorter one is the caller's to refuse or read again.
pub(crate) fn cut_long_image(file: &std::fs::File, want: u64) -> Result<()> {
    let meta = file.metadata().map_err(Error::from)?;
    if meta.is_file() && meta.len() > want {
        tracing::warn!(
            target: "freemkv::disc",
            have = meta.len(),
            want,
            "the image is longer than the disc; cutting the excess"
        );
        file.set_len(want).map_err(Error::from)?;
    }
    Ok(())
}

// [`cut_long_image`] for the image at `path`, once the disc was compared with it. Without
// `same` whose the excess is was not shown, so it stays.
pub(crate) fn cut_if_checked(path: &std::path::Path, image: &ImageState, same: bool) -> Result<()> {
    if image.len <= image.want {
        return Ok(());
    }
    if !same {
        tracing::warn!(
            target: "freemkv::disc",
            have = image.len,
            want = image.want,
            "the image is longer than the disc and was not shown to be this disc's; keeping the excess"
        );
        return Ok(());
    }
    // An undo knows its image by this length: cut, the next run would drop it unapplied.
    let undo = names::names_undo_path(path);
    if undo.try_exists().unwrap_or(true) {
        tracing::warn!(
            target: "freemkv::disc",
            have = image.len,
            want = image.want,
            undo = %undo.display(),
            "the image is longer than the disc, but a decrypted-name undo is left; keeping the excess"
        );
        return Ok(());
    }
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(Error::from)?;
    cut_long_image(&f, image.want)
}

// No recovered data at `path`: missing, or an EMPTY REGULAR file. A device reports length 0
// whatever it holds, so it never counts as empty. A stat error other than "not found" is an error.
pub(crate) fn no_image(path: &std::path::Path) -> Result<bool> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.is_file() && m.len() == 0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(Error::from(e)),
    }
}

// Whether the output is a REGULAR FILE — governs pre-sizing. A
// metadata error defaults to `true` (patch's prior behavior).
pub(crate) fn output_is_regular(m: std::io::Result<std::fs::Metadata>) -> bool {
    m.map(|md| md.file_type().is_file()).unwrap_or(true)
}

// Whether a failed sync of the output means lost data: a regular file or a block device. A pipe,
// a terminal, /dev/null or a raw (character) device has nothing to sync.
pub(crate) fn output_must_sync(m: std::io::Result<std::fs::Metadata>) -> bool {
    #[cfg(unix)]
    let block = {
        use std::os::unix::fs::FileTypeExt as _;
        m.as_ref().is_ok_and(|m| m.file_type().is_block_device())
    };
    #[cfg(not(unix))]
    let block = false;
    block || output_is_regular(m)
}

// A fresh sweep MUST start from an empty mapfile: if the stale file
// survives, the NEW disc inherits the OLD disc's `Finished` ranges and the
// ISO is silently zero-filled there. `NotFound` is fine; anything else aborts.
pub(crate) fn stale_mapfile_removed(r: std::io::Result<()>) -> Result<()> {
    match r {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::from(e)),
    }
}

// Removes the decrypted-name undo of an image a fresh sweep replaces. One left behind no longer
// matches the new image, and settling drops it.
pub(super) fn drop_names_undo(path: &std::path::Path) {
    if let Err(e) = names::remove_names_undo(path) {
        tracing::warn!(target: "freemkv::udf", error = %e, "stale decrypted-name undo not removed");
    }
}

// An image cut shorter than this ends before its volume descriptors do: too little to keep, and
// nothing tells whose it is.
pub(crate) const MIN_CUT_IMAGE: u64 = (patch::WITNESS_LBA as u64 + patch::WITNESS_SECTORS) * 2048;

// The image's bytes past the end of its `map`, which say nothing of whether they were read: a
// mapfile cut short. `None` for an image no longer than its map, a device, or no image.
fn unrecorded_tail(path: &std::path::Path, map: &mapfile::Mapfile) -> Result<Option<(u64, u64)>> {
    let image = image_state(path, map.total_size())?;
    Ok((image.len > image.want).then(|| (image.want, image.len - image.want)))
}

// Padding a copy tool or file system may leave after the disc: up to the largest exFAT cluster.
const IMAGE_PADDING: u64 = 32 << 20;

// Whether `map` ends before the image at `path` does, with the rest never read: no entry at
// all, or more than padding whose end is still the zeros an image is created with.
fn map_ends_early(path: &std::path::Path, map: &mapfile::Mapfile) -> Result<bool> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Some((at, len)) = unrecorded_tail(path, map)? else {
        return Ok(false);
    };
    if at == 0 {
        return Ok(true);
    }
    if len > IMAGE_PADDING {
        let mut end = vec![0u8; 64 << 10];
        let mut f = std::fs::File::open(path).map_err(Error::from)?;
        f.seek(SeekFrom::End(-(end.len() as i64)))
            .map_err(Error::from)?;
        f.read_exact(&mut end).map_err(Error::from)?;
        if end.iter().all(|&b| b == 0) {
            return Ok(true);
        }
    }
    tracing::warn!(
        target: "freemkv::disc",
        mapped = at,
        image = at + len,
        "the image is longer than its mapfile covers; taking the rest as padding or appended data"
    );
    Ok(false)
}

// The image's length and the end of its map's Finished data, when that lies past the image: it
// was cut. Unread or damaged sectors there are no loss. `None` for a device or a missing image.
fn cut_image(path: &std::path::Path, map: &mapfile::Mapfile) -> Result<Option<(u64, u64)>> {
    let image = image_state(path, map.total_size())?;
    if image.len == 0 && !path.try_exists().map_err(Error::from)? {
        return Ok(None);
    }
    let finished = map.ranges_with(&[mapfile::SectorStatus::Finished]);
    let end = finished.last().map_or(0, |&(p, n)| p.saturating_add(n));
    Ok((end > image.len).then_some((image.len, end)))
}

/// Refuse the image at `path` as a whole-disc image (`iso://` copy, `dir://` extract) when its
/// sidecar mapfile says part of the disc is not in it: it was staged for an MKV rip (a recorded
/// scope), its rip was stopped, the mapfile is empty or ends more than 32 MiB before an image that
/// still ends in zeros ([`Error::ImageScoped`]), or the image was cut shorter than what was read
/// ([`Error::ImageTruncated`]). A shorter or written tail past the mapfile is taken for padding
/// or appended data, and logged. Recorded damage does not refuse it. A missing mapfile is fine;
/// an unreadable one is an error.
pub fn ensure_whole_image(path: &std::path::Path) -> Result<()> {
    match mapfile::Mapfile::load(&mapfile::mapfile_path_for(path)) {
        Ok(map) if map.is_partial() || map_ends_early(path, &map)? => Err(Error::ImageScoped {
            path: path.display().to_string(),
        }),
        Ok(map) => match cut_image(path, &map)? {
            Some((have, want)) => Err(Error::ImageTruncated { have, want }),
            None => Ok(()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::from(e)),
    }
}

/// Refuse muxing `titles` (indices into `disc.titles`, scanned from the image at `path`) when
/// some sector of their extents is not in the image: outside the scope of an image staged for
/// an MKV rip, or never read (a sweep stopped part-way, or past the end of a cut mapfile), both
/// [`Error::ImageScoped`]; or when an image cut since it was read holds none of them whole
/// ([`Error::ImageTruncated`]). Checked by extents, so a staging mux that re-maps its titles
/// against the staged image still passes. An image with no mapfile passes unchecked. Units that
/// could not be decrypted are not looked for.
pub fn ensure_titles_staged(
    path: &std::path::Path,
    disc: &libfreemkv::Disc,
    titles: &[usize],
) -> Result<()> {
    let map = match mapfile::Mapfile::load(&mapfile::mapfile_path_for(path)) {
        Ok(map) => map,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::from(e)),
    };
    titles_staged_in(&map, path, disc, titles)
}

// [`ensure_titles_staged`] by a mapfile already read.
pub(crate) fn titles_staged_in(
    map: &mapfile::Mapfile,
    path: &std::path::Path,
    disc: &libfreemkv::Disc,
    titles: &[usize],
) -> Result<()> {
    // In scope is not enough: a sweep stopped part-way leaves NonTried there too, in a
    // whole-disc map as in a staged one.
    let mut unread = map.ranges_with(&[mapfile::SectorStatus::NonTried]);
    // Past every entry, so the list stays in order.
    unread.extend(unrecorded_tail(path, map)?);
    let cut = cut_image(path, map)?;
    // A whole image with nothing left unread, and not cut since, holds every title.
    if map.scope().is_none() && unread.is_empty() && cut.is_none() {
        return Ok(());
    }
    let count = disc.titles.len();
    if let Some(&index) = titles.iter().find(|&&i| i >= count) {
        return Err(Error::DiscTitleRange { index, count });
    }
    // Read once, but past the end of an image that was cut since.
    let lost = cut.map_or_else(Vec::new, |(have, want)| {
        let finished = map.ranges_with(&[mapfile::SectorStatus::Finished]);
        mapfile::intersect(&finished, &[(have, want - have)])
    });
    let mut held = titles.is_empty();
    for &i in titles {
        let mut whole = true;
        for e in &disc.titles[i].extents {
            let want = (e.start_lba as u64 * 2048, e.sector_count as u64 * 2048);
            let staged = map.scope().is_none_or(|scope| {
                let have: u64 = mapfile::intersect(&[want], scope).iter().map(|r| r.1).sum();
                have == want.1
            });
            if !staged || !mapfile::intersect(&[want], &unread).is_empty() {
                return Err(Error::ImageScoped {
                    path: path.display().to_string(),
                });
            }
            whole &= mapfile::intersect(&[want], &lost).is_empty();
        }
        held |= whole;
    }
    // A title ahead of the cut can still be muxed: only a list without one is refused.
    match cut {
        Some((have, want)) if !held => Err(Error::ImageTruncated { have, want }),
        _ => Ok(()),
    }
}

// Whether `map`, of the image at `path`, leaves room for an unread title: it records a scope,
// has sectors never read, ends before the image, or was read past the image's end.
pub(crate) fn may_lack_titles(map: &mapfile::Mapfile, path: &std::path::Path) -> Result<bool> {
    Ok(
        map.is_partial()
            || unrecorded_tail(path, map)?.is_some()
            || cut_image(path, map)?.is_some(),
    )
}
