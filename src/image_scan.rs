//! An image's scan kept for a later open of the same image (an app's Open, then its Start).
//! It is used only while the file is provably the one that was scanned and the scan recorded
//! no read error; otherwise the image is scanned again. A read error the library only logs
//! (the MKB, a playlist) is not seen here: that scan is kept as it is.

use crate::image::{ImageSource, OpenImageOptions, OpenedImage, raw_reader, scan_image_halted};
use std::time::SystemTime;

/// A scan of an image and the state of the file it was made from. Made only here, so it has the
/// options every image open scans with.
///
/// Kept scans are for `iso://` files on a file system that keeps a change time and a file ID
/// (not FAT or exFAT on Windows). A `dir://` folder has no one file to check: it is always
/// scanned again.
/// A scan that recorded a read error is not used again either.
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
        Ok(Self::keep(source, disc, before))
    }

    // `disc` as scanned from `source`, whose file was as `before` when the scan began.
    fn keep(source: &ImageSource, disc: libfreemkv::Disc, before: Option<FileStamp>) -> Self {
        // A read error may be gone by the next open; a verdict on the disc is not.
        let failed =
            |e: &Option<libfreemkv::Error>| matches!(e, Some(libfreemkv::Error::IoError { .. }));
        let before = before.filter(|_| !failed(&disc.aacs_error) && !failed(&disc.css_error));
        ImageScan {
            source: source.clone(),
            disc,
            // A file that changed under its scan is scanned again.
            stamp: before.filter(|s| FileStamp::of(source).as_ref() == Some(s)),
        }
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u128,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    // A file this freshly written may be written again within one tick of its file system's
    // clock (2 s on FAT) and look the same.
    const SETTLE_SECS: i64 = 3;

    fn of(source: &ImageSource) -> Option<Self> {
        let ImageSource::Iso(path) = source else {
            return None;
        };
        // Never open a pipe, which waits for its writer.
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        // Through a new handle: a network file system may answer for a path from its cache.
        let file = std::fs::File::open(path).ok()?;
        let m = file.metadata().ok()?;
        if !m.is_file() {
            return None;
        }
        Self::of_file(&file, &m)
    }

    #[cfg(unix)]
    fn of_file(_file: &std::fs::File, m: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            dev: m.dev(),
            ino: m.ino().into(),
            len: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }

    // `None` where the file system keeps no change time (FAT, exFAT) or gives no file ID.
    #[cfg(windows)]
    #[allow(unsafe_code)]
    fn of_file(file: &std::fs::File, m: &std::fs::Metadata) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;

        const FILE_BASIC_INFO: i32 = 0;
        const FILE_ID_INFO: i32 = 18;
        unsafe extern "system" {
            fn GetFileInformationByHandleEx(
                file: *mut std::ffi::c_void,
                class: i32,
                info: *mut std::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        let read = |class: i32, info: &mut [u64]| {
            // SAFETY: a valid handle, and a live, aligned buffer of the size passed.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle().cast(),
                    class,
                    info.as_mut_ptr().cast(),
                    std::mem::size_of_val(info) as u32,
                )
            };
            ok != 0
        };
        // Created, accessed, written, changed; then the attributes.
        let mut basic = [0u64; 5];
        // The volume's serial number, then the file's 128-bit ID.
        let mut id = [0u64; 3];
        if !read(FILE_BASIC_INFO, &mut basic) || !read(FILE_ID_INFO, &mut id) || basic[3] == 0 {
            return None;
        }
        // 100 ns units since 1601.
        let since_epoch = |t: u64| {
            let t = t as i64 - 116_444_736_000_000_000;
            (t.div_euclid(10_000_000), t.rem_euclid(10_000_000) * 100)
        };
        Some(FileStamp {
            dev: id[0],
            ino: u128::from(id[2]) << 64 | u128::from(id[1]),
            len: m.len(),
            modified: since_epoch(basic[2]),
            changed: since_epoch(basic[3]),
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

#[cfg(test)]
#[path = "image_scan_tests.rs"]
mod tests;
