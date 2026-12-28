//! An image's scan kept for a later open of the same image (an app's Open, then its Start).
//! It is used only while the file is provably the one that was scanned; whenever that is in
//! doubt the image is scanned again, so a kept scan never makes an open fail.

use crate::image::{ImageSource, OpenImageOptions, OpenedImage, raw_reader, scan_image_halted};
use std::time::SystemTime;

/// A scan of an image and the state of the file it was made from. Made only here, so it has the
/// options every image open scans with.
///
/// Kept scans are for `iso://` files on Unix, whose change time no program can set back. A
/// `dir://` folder has no one file to check, and Windows gives no change time: both are always
/// scanned again.
pub struct ImageScan {
    source: ImageSource,
    disc: libfreemkv::Disc,
    // `None`: never used again without a new scan.
    stamp: Option<FileStamp>,
}

impl ImageScan {
    /// Scan `source` with no key call, stopped by `halt`.
    pub fn scan(source: &ImageSource, halt: Option<&libfreemkv::Halt>) -> crate::Result<Self> {
        Self::scan_at(source, halt, SystemTime::now())
    }

    // [`Self::scan`] at `now` (the clock, but for tests).
    pub(crate) fn scan_at(
        source: &ImageSource,
        halt: Option<&libfreemkv::Halt>,
        now: SystemTime,
    ) -> crate::Result<Self> {
        let before = FileStamp::of(source).filter(|s| s.settled(now));
        let (disc, _reader) = scan_image_halted(source, halt)?;
        Ok(ImageScan {
            source: source.clone(),
            disc,
            // A file that changed under its scan is scanned again.
            stamp: before.filter(|s| FileStamp::of(source).as_ref() == Some(s)),
        })
    }

    pub fn source(&self) -> &ImageSource {
        &self.source
    }

    pub fn disc(&self) -> &libfreemkv::Disc {
        &self.disc
    }

    /// This scan while the file is the one it was made from, else a new one.
    pub fn refreshed(self, halt: Option<&libfreemkv::Halt>) -> crate::Result<Self> {
        match self.stands() {
            true => Ok(self),
            false => Self::scan(&self.source, halt),
        }
    }

    /// [`open_image_with_traced`](crate::open_image_with_traced) without scanning the image
    /// again while the file is the one this scan was made from ([`OpenedImage::prescanned`]).
    /// A disc in `opts` is used instead of this scan.
    pub fn open(
        self,
        opts: OpenImageOptions,
    ) -> (
        crate::Result<OpenedImage>,
        libfreemkv::aacs::trace::ResolutionTrace,
    ) {
        let source = self.source.clone();
        crate::image::open_scanned(&source, opts, Some(self))
    }

    fn stands(&self) -> bool {
        self.stamp.is_some() && FileStamp::of(&self.source) == self.stamp
    }

    // The disc and a raw reader over the file it was scanned from, or `None` to scan again. The
    // file is checked after the reader is open: a file put there later is not the one it reads.
    pub(crate) fn reopened(self) -> Option<(libfreemkv::Disc, Box<dyn libfreemkv::SectorSource>)> {
        let reader = raw_reader(&self.source).ok()?;
        self.stands().then_some((self.disc, reader))
    }
}

/// What tells one state of a file from another: any write, and any other file put in its place,
/// changes it. Times are seconds and nanoseconds since the epoch.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl FileStamp {
    // A file this freshly written may be written again within one tick of its file system's
    // clock (2 s on FAT) and look the same.
    const SETTLE_SECS: i64 = 3;

    fn of(source: &ImageSource) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let ImageSource::Iso(path) = source else {
            return None;
        };
        // Never open a pipe, which waits for its writer.
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        // Through a new handle: a network file system may answer for a path from its cache.
        let m = std::fs::File::open(path).ok()?.metadata().ok()?;
        m.is_file().then(|| FileStamp {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }

    fn settled(&self, now: SystemTime) -> bool {
        let Ok(now) = now.duration_since(SystemTime::UNIX_EPOCH) else {
            return false;
        };
        let now = now.as_secs() as i64;
        [self.modified.0, self.changed.0]
            .iter()
            .all(|t| now.saturating_sub(*t) > Self::SETTLE_SECS)
    }
}

/// No state of a file is known well enough here: every image is scanned again.
#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileStamp {}

#[cfg(not(unix))]
impl FileStamp {
    fn of(_source: &ImageSource) -> Option<Self> {
        None
    }

    fn settled(&self, _now: SystemTime) -> bool {
        match *self {}
    }
}

#[cfg(test)]
#[path = "image_scan_tests.rs"]
mod tests;
