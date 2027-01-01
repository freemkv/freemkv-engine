use super::*;
use crate::image::scan_hook;
use crate::test_fixtures::{Answer, Calls, Fx, K1, K2, bd_image, clear_folder, factory};
use libfreemkv::keys::KeyScope;
use std::path::Path;
use std::time::Duration;

fn options(keys: &[[u8; 16]]) -> OpenImageOptions {
    OpenImageOptions {
        scope: Some(KeyScope::Titles(vec![0])),
        ..OpenImageOptions::resolve(factory(&[(Answer::Keydb, keys)], &Calls::default()))
    }
}

// `src`'s scan, as made long after the file was last written.
fn settled_scan(src: &ImageSource) -> ImageScan {
    let later = SystemTime::now() + Duration::from_secs(60);
    ImageScan::scan_at(src, None, later).unwrap()
}

// What `f` returns, and how many image scans it made.
fn counting<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let scans = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = scans.clone();
    scan_hook::set(move |at| {
        if at == scan_hook::At::Start {
            seen.set(seen.get() + 1)
        }
    });
    let out = f();
    scan_hook::clear();
    (out, scans.get())
}

fn image(fx: &Fx, dir: &Path) -> (std::path::PathBuf, ImageSource) {
    let iso = fx.write(dir, "d.iso");
    (iso.clone(), ImageSource::Iso(iso))
}

fn extents(disc: &libfreemkv::Disc) -> Vec<Vec<(u32, u32)>> {
    (disc.titles.iter())
        .map(|t| {
            let sectors = t.extents.iter().map(|e| (e.start_lba, e.sector_count));
            sectors.collect()
        })
        .collect()
}

// An unchanged file is not scanned again, and opens as a fresh scan of it does: the same titles
// and keys.
#[test]
fn a_kept_scan_of_an_unchanged_image_opens_without_a_scan() {
    let fx = bd_image(&[Some(K1), Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let (_, src) = image(&fx, dir.path());
    let fresh = crate::open_image_with(&src, options(&[K1])).unwrap();
    let scan = settled_scan(&src);
    let ((opened, _), scans) = counting(|| scan.refreshed(None).unwrap().open(options(&[K1])));
    let opened = opened.unwrap();
    assert_eq!(scans, 0);
    assert!(opened.prescanned);
    assert_eq!(extents(&opened.disc), extents(&fresh.disc));
    assert_eq!(opened.disc.media_id(), fresh.disc.media_id());
    assert!(opened.keys.covers(&KeyScope::Titles(vec![0])));
    assert_eq!(
        opened.reader.capacity_sectors(),
        fresh.reader.capacity_sectors()
    );
}

// A changed file is scanned again and opens as it is now: written over with its old size and
// modified time, or another file moved into its place.
#[test]
fn a_kept_scan_of_a_replaced_image_is_scanned_again() {
    let (was, now) = (bd_image(&[Some(K1)], 1), bd_image(&[Some(K2)], 1));
    assert_eq!(was.img.image.len(), now.img.image.len());
    for moved in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (iso, src) = image(&was, dir.path());
        let modified = std::fs::metadata(&iso).unwrap().modified().unwrap();
        let scan = settled_scan(&src);
        // Past one tick of the file system's clock, which `settled_scan` does not wait for.
        std::thread::sleep(Duration::from_millis(50));
        let to = match moved {
            true => now.write(dir.path(), "new.iso"),
            false => now.write(dir.path(), "d.iso"),
        };
        let file = std::fs::File::options().write(true).open(&to).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        if moved {
            std::fs::rename(&to, &iso).unwrap();
        }
        // Only the new image's key: the old one's scan and keys would not do.
        let ((opened, _), scans) = counting(|| scan.open(options(&[K2])));
        assert!(!opened.unwrap().prescanned, "moved {moved}");
        assert_eq!(scans, 1, "moved {moved}");
    }
}

// Another title list in the same place is the one opened, also when the caller looks first.
#[test]
fn a_replaced_image_opens_with_its_own_titles() {
    let dir = tempfile::tempdir().unwrap();
    let (_, src) = image(&bd_image(&[Some(K1)], 1), dir.path());
    let scan = settled_scan(&src);
    image(&bd_image(&[Some(K1), Some(K1)], 1), dir.path());
    let scan = scan.refreshed(None).unwrap();
    assert_eq!(scan.disc().titles.len(), 2);
    let opened = scan.open(options(&[K1])).0.unwrap();
    assert_eq!(opened.disc.titles.len(), 2);
}

// A file written just before its scan may be written again unseen: its scan is not kept.
#[test]
fn a_scan_of_a_file_just_written_is_not_used_again() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let (_, src) = image(&fx, dir.path());
    let scan = ImageScan::scan(&src, None).unwrap();
    let ((opened, _), scans) = counting(|| scan.open(options(&[K1])));
    assert!(!opened.unwrap().prescanned);
    assert_eq!(scans, 1);
}

// A read error the scan met may be gone at the next open; what it found out about the disc is
// not.
#[test]
fn a_scan_that_met_a_read_error_is_not_used_again() {
    use libfreemkv::Error;
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let (_, src) = image(&fx, dir.path());
    let eio = || Error::from(std::io::Error::from_raw_os_error(5));
    for (aacs_error, css_error, want) in [
        (Some(eio()), None, 1),
        (None, Some(eio()), 1),
        (Some(Error::AacsNoKeys), None, 0),
    ] {
        let case = format!("{aacs_error:?} {css_error:?}");
        let ImageScan {
            mut disc, stamp, ..
        } = settled_scan(&src);
        if aacs_error.is_some() {
            disc.aacs = None;
        }
        disc.aacs_error = aacs_error;
        disc.css_error = css_error;
        let scan = ImageScan::keep(&src, disc, stamp);
        let ((opened, _), scans) = counting(|| scan.open(options(&[K1])));
        assert_eq!(scans, want, "{case}");
        assert!(want == 0 || opened.is_ok(), "{case}");
    }
}

// Where a disc given in the options is refused, a kept scan ends as a fresh one does: an image
// whose key file cannot be read, and a folder, which is always scanned.
#[test]
fn a_kept_scan_ends_as_a_fresh_scan_does() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = bd_image(&[Some(K1)], 1);
    let (start, sectors) = *fx.metadata.last().unwrap();
    fx.img.image[start as usize * 2048..(start + sectors) as usize * 2048].fill(0);
    let (_, unreadable) = image(&fx, dir.path());
    let folder = dir.path().join("tree");
    clear_folder(&folder);
    for (src, scanned) in [
        (unreadable, if cfg!(unix) { 0 } else { 1 }),
        (ImageSource::Dir(folder), 1),
    ] {
        let fresh = crate::open_image_with(&src, options(&[K1]));
        let fresh = fresh.map(|_| ()).map_err(|e| e.code());
        if matches!(src, ImageSource::Dir(_)) {
            assert_eq!(fresh, Ok(()));
        }
        let scan = settled_scan(&src);
        let ((kept, _), scans) = counting(|| scan.open(options(&[K1])));
        assert_eq!(kept.map(|_| ()).map_err(|e| e.code()), fresh, "{src:?}");
        assert_eq!(scans, scanned, "{src:?}");
    }
}

// The drive's disc (the insert-the-disc Retry) is used, not the kept scan: it has the Volume ID.
#[test]
fn a_disc_in_the_options_outranks_the_kept_scan() {
    let dir = tempfile::tempdir().unwrap();
    let (_, src) = image(&bd_image(&[Some(K1)], 1), dir.path());
    let mut drive = bd_image(&[Some(K1)], 1).disc;
    drive.volume_id = "FROM THE DRIVE".into();
    let opts = OpenImageOptions {
        disc: Some(drive),
        ..options(&[K1])
    };
    let opened = settled_scan(&src).open(opts).0.unwrap();
    assert_eq!(opened.disc.volume_id, "FROM THE DRIVE");
}
