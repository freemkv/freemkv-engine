use super::*;
use crate::test_fixtures::{K1, bd_image};

#[test]
fn parse_error_code_splits_code_and_data() {
    assert_eq!(parse_error_code("E6009"), Some((6009, "")));
    assert_eq!(parse_error_code("E7022: abcdef"), Some((7022, "abcdef")));
    assert_eq!(parse_error_code("E5000: 13"), Some((5000, "13")));
    assert_eq!(
        parse_error_code("E99999"),
        None,
        "no libfreemkv code is wider than u16"
    );
    assert_eq!(parse_error_code("No drive found"), None);
    assert_eq!(parse_error_code("E"), None);
    assert_eq!(parse_error_code("Eabc"), None);
}

// Agrees with the library's own reading of every error it renders, and of any text.
#[test]
fn error_code_matches_the_library() {
    for e in [
        libfreemkv::Error::MkvInvalid,
        libfreemkv::Error::Halted,
        libfreemkv::Error::MkvSourceInvalid,
    ] {
        let code = e.code();
        let io: std::io::Error = e.into();
        assert_eq!(error_code(&io), Some(code));
        assert_eq!(error_code(&io), libfreemkv::error_code(&io));
    }
    assert_eq!(error_code(&std::io::Error::other("disk full")), None);
    for s in ["E99999", "E65536: x", "E65535", "E7022: a", "E", "E-1", "x"] {
        let io = std::io::Error::other(s);
        assert_eq!(error_code(&io), libfreemkv::error_code(&io), "{s}");
        assert_eq!(parse_error_code(s).map(|(c, _)| c), error_code(&io), "{s}");
    }
}

#[test]
fn image_source_urls_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let d = ImageSource::from_path(dir.path());
    assert!(matches!(d, ImageSource::Dir(_)));
    assert_eq!(ImageSource::from_url(&d.url()), Some(d.clone()));
    let iso = ImageSource::from_path(dir.path().join("x.iso"));
    assert!(matches!(iso, ImageSource::Iso(_)));
    assert_eq!(ImageSource::from_url(&iso.url()), Some(iso));
    assert_eq!(ImageSource::from_url("mkv:///tmp/a.mkv"), None);
}

#[test]
fn open_image_reports_a_missing_image_as_a_scan_error() {
    let src = ImageSource::Iso("/nonexistent/freemkv/none.iso".into());
    let err = open_image(&src, &KeyParams::default())
        .map(|_| ())
        .unwrap_err();
    assert!(
        matches!(&err, Error::IoError { source, .. } if source.kind() == std::io::ErrorKind::NotFound),
        "{err:?}"
    );
}

// Counts reads of the UDF anchor (LBA 256); reads touching `fail` fail with EIO.
struct Probe<S> {
    inner: S,
    anchor_reads: usize,
    fail: Option<(u32, u32)>,
}

impl<S: libfreemkv::SectorSource> libfreemkv::SectorSource for Probe<S> {
    fn capacity_sectors(&self) -> u32 {
        self.inner.capacity_sectors()
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> libfreemkv::Result<usize> {
        let end = lba + count as u32;
        if (lba..end).contains(&256) {
            self.anchor_reads += 1;
        }
        if self.fail.is_some_and(|(s, e)| s < end && lba < e) {
            return Err(Error::from(std::io::Error::from_raw_os_error(5)));
        }
        self.inner.read_sectors(lba, count, buf, recovery)
    }
}

// An OS error reading the image's key file is that I/O error, not "a different disc".
#[test]
fn a_key_file_read_error_is_an_io_error_not_a_disc_mismatch() {
    let fx = bd_image(&[Some(K1)], 1);
    let inf = *fx.metadata.last().unwrap();
    let mut r = Probe {
        inner: fx.source(),
        anchor_reads: 0,
        fail: Some((inf.0, inf.0 + inf.1)),
    };
    let err = check_prescanned(&fx.disc, &mut r, None, None, &[], None).unwrap_err();
    assert!(
        matches!(&err, Error::IoError { source, .. } if source.raw_os_error() == Some(5)),
        "{err:?}"
    );
}

// With a sidecar, the pre-scanned check parses the image's UDF once.
#[test]
fn a_prescanned_check_parses_the_udf_once() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let total = fx.img.image.len() as u64;
    let mut map = Mapfile::create(&dir.path().join("d.mapfile"), total, "t").unwrap();
    map.record(0, total, crate::SectorStatus::Finished).unwrap();
    let mut r = Probe {
        inner: fx.source(),
        anchor_reads: 0,
        fail: None,
    };
    check_prescanned(&fx.disc, &mut r, Some(&map), None, &[], None).unwrap();
    assert_eq!(r.anchor_reads, 1);
}

// Every refusal a top-up keeps comes back with its own code and text; Missing and a
// Stop are never kept.
#[test]
fn a_kept_refusal_rebuilds_to_itself() {
    let kept = [
        Error::KeyServiceUnavailable,
        Error::KeyServiceUnauthorized,
        Error::KeyServiceRateLimited,
        Error::AacsVidNeedsDisc,
        Error::FmtsKeyMissing,
        Error::DecryptFailed,
        Error::KeydbConnect {
            host: "h.test".into(),
        },
        Error::KeydbHttp { status: 403 },
        Error::KeydbInvalid,
        Error::KeydbWrite { path: "/k".into() },
        Error::KeydbParse,
        Error::KeydbLoad { path: "/k".into() },
        Error::KeydbUnsupportedScheme {
            scheme: "ftp".into(),
        },
        Error::KeydbTooManyRedirects,
        Error::from(std::io::Error::from_raw_os_error(28)),
        Error::from(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
    ];
    for e in kept {
        let back = Remembered::of(&e).expect("kept").rebuild();
        assert_eq!((back.code(), back.to_string()), (e.code(), e.to_string()));
    }
    let missing = Error::NoDiscKey {
        disc_hash: String::new(),
    };
    assert!(Remembered::of(&missing).is_none());
    assert!(Remembered::of(&Error::WholeDiscKeyMissing).is_none());
    assert!(Remembered::of(&Error::Halted).is_none());
}

// A kept OS error keeps its kind and errno: `RipOutcome::Failed.kind` reads them.
#[test]
fn a_kept_io_refusal_keeps_its_os_error() {
    let errors = [
        std::io::Error::from_raw_os_error(28),
        std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    ];
    for io in errors {
        let want = (io.kind(), io.raw_os_error());
        let back: std::io::Error = Remembered::of(&Error::from(io)).unwrap().rebuild().into();
        assert_eq!((back.kind(), back.raw_os_error()), want);
    }
}

// A Stop raised while an image scan runs wins over the error that scan then returns: the
// caller is told `Halted`, never the scan's own failure.
#[test]
fn a_scan_that_fails_after_a_stop_is_halted() {
    let halt = libfreemkv::Halt::new();
    let stop = halt.clone();
    scan_hook::set(move |at| {
        if at == scan_hook::At::Start {
            stop.cancel();
        }
    });
    let src = ImageSource::Iso("/nonexistent/freemkv/stopped.iso".into());
    let r = scan_image_halted(&src, Some(&halt)).map(|_| ());
    scan_hook::clear();
    assert!(matches!(r, Err(Error::Halted)), "{r:?}");
    // With no Stop the same scan is its own error.
    let r = scan_image_halted(&src, Some(&libfreemkv::Halt::new())).map(|_| ());
    assert!(matches!(r, Err(Error::IoError { .. })), "{r:?}");
}

// `intrinsic_id` is the AACS disc hash alone: a non-AACS disc (DVD/CSS, clear BD) has none,
// so its image, with no `/AACS/Unit_Key_RO.inf`, is not refused as another disc.
#[test]
fn a_prescanned_non_aacs_disc_matches_its_image_without_a_key_file() {
    let dir = tempfile::tempdir().unwrap();
    crate::test_fixtures::clear_folder(dir.path());
    let (mut disc, mut reader) = libfreemkv::scan_dir(dir.path(), Default::default()).unwrap();
    for format in [libfreemkv::DiscFormat::BluRay, libfreemkv::DiscFormat::Dvd] {
        disc.format = format;
        assert!(disc.aacs.is_none() && disc.intrinsic_id().is_none());
        check_prescanned(&disc, reader.as_mut(), None, None, &[], None).expect("its own image");
    }
    let fx = bd_image(&[Some(K1)], 1);
    let hash = fx.disc.aacs.as_ref().map(|a| a.disc_hash.as_str());
    assert_eq!(fx.disc.intrinsic_id(), hash, "the AACS disc hash");
}

// Reports a different capacity from the image it wraps.
struct Capacity<S>(S, u32);
impl<S: libfreemkv::SectorSource> libfreemkv::SectorSource for Capacity<S> {
    fn capacity_sectors(&self) -> u32 {
        self.1
    }
    fn read_sectors(
        &mut self,
        lba: u32,
        count: u16,
        buf: &mut [u8],
        recovery: bool,
    ) -> libfreemkv::Result<usize> {
        self.0.read_sectors(lba, count, buf, recovery)
    }
}

#[test]
fn a_prescanned_disc_larger_than_its_image_is_truncated() {
    let fx = bd_image(&[Some(K1)], 1);
    let want = fx.disc.capacity_sectors;
    let mut short = Capacity(fx.source(), want - 1);
    let err = check_prescanned(&fx.disc, &mut short, None, None, &[], None).unwrap_err();
    assert!(
        matches!(
            err,
            Error::ImageTruncated { have, want: w }
                if have == (want as u64 - 1) * 2048 && w == want as u64 * 2048
        ),
        "{err:?}"
    );
    let mut long = Capacity(fx.source(), want + 1);
    let err = check_prescanned(&fx.disc, &mut long, None, None, &[], None).unwrap_err();
    assert!(
        matches!(
            err,
            Error::MapfileInvalid {
                kind: "disc-mismatch"
            }
        ),
        "{err:?}"
    );
}

#[test]
fn only_an_unread_key_file_extent_counts_as_unread() {
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let total = fx.img.image.len() as u64;
    let inf = *fx.metadata.last().unwrap();
    let map_with = |tag: &str, lba: u32| {
        let mut map = Mapfile::create(&dir.path().join(tag), total, "t").unwrap();
        map.record(0, total, crate::SectorStatus::Finished).unwrap();
        map.record(lba as u64 * 2048, 2048, crate::SectorStatus::NonTrimmed)
            .unwrap();
        map
    };
    let mut r = fx.source();
    let fs = libfreemkv::read_filesystem(&mut r).unwrap();
    assert!(inf.0 > 8, "the key file is not at the start of the image");
    let elsewhere = map_with("a.mapfile", 1);
    assert!(!key_file_unread(Some(&elsewhere), Some(&fs), &mut r).unwrap());
    let inside = map_with("b.mapfile", inf.0);
    assert!(key_file_unread(Some(&inside), Some(&fs), &mut r).unwrap());
    assert!(!key_file_unread(None, Some(&fs), &mut r).unwrap());
}

#[test]
fn an_unparseable_sidecar_is_a_mapfile_error_not_an_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("d.iso");
    std::fs::write(crate::mapfile_path_for(&iso), [0xff, 0xfe, 0xfd]).unwrap();
    let err = load_sidecar(&ImageSource::Iso(iso.clone())).unwrap_err();
    assert!(matches!(err, Error::MapfileInvalid { .. }), "{err:?}");
    std::fs::remove_file(crate::mapfile_path_for(&iso)).unwrap();
    assert!(load_sidecar(&ImageSource::Iso(iso)).unwrap().is_none());
}

// Every key-service failure a top-up keeps comes back as itself, never as an I/O error.
#[test]
fn every_kept_key_service_failure_rebuilds_as_itself() {
    let all = [
        Error::KeyServiceUnavailable,
        Error::KeyServiceUnauthorized,
        Error::KeyServiceRateLimited,
        Error::KeyServiceUrlInvalid,
        Error::KeyServiceTokenInvalid,
        Error::KeyServiceHostNotFound,
        Error::KeyServiceTls,
        Error::KeyServiceTimeout,
        Error::KeyServiceServerError,
        Error::KeyServiceBadReply,
    ];
    assert_eq!(
        all.each_ref().map(Error::code),
        libfreemkv::error::KEY_SERVICE_FAILURES
    );
    for e in all {
        let back = Remembered::of(&e).expect("kept").rebuild();
        assert_eq!(back.key_service_failure().map(|k| k.code()), Some(e.code()));
    }
}

// A BD/UHD key file read whole decides: a copy the sweep left unread does not hand the
// verdict to the sidecar.
#[test]
fn an_unread_copy_of_a_read_bd_key_file_does_not_count_as_unread() {
    use libfreemkv::SectorSource;
    let fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("disc");
    fx.write_folder(&folder);
    std::fs::create_dir_all(folder.join("AACS/DUPLICATE")).unwrap();
    let copy = folder.join("AACS/DUPLICATE/Unit_Key_RO.inf");
    std::fs::copy(folder.join("AACS/Unit_Key_RO.inf"), copy).unwrap();
    let mut r = libfreemkv::DirImage::open(&folder).unwrap();
    let total = r.capacity_sectors() as u64 * 2048;
    let fs = libfreemkv::read_filesystem(&mut r).unwrap();
    let (lba, _) = fs
        .file_extents(&mut r, "/AACS/DUPLICATE/Unit_Key_RO.inf")
        .unwrap()[0];
    let mut map = Mapfile::create(&dir.path().join("m.mapfile"), total, "t").unwrap();
    map.record(0, total, crate::SectorStatus::Finished).unwrap();
    map.record(lba as u64 * 2048, 2048, crate::SectorStatus::NonTrimmed)
        .unwrap();
    assert!(!key_file_unread(Some(&map), Some(&fs), &mut r).unwrap());
}

#[test]
fn a_stopped_prescanned_check_is_halted() {
    let fx = bd_image(&[Some(K1)], 1);
    let halt = libfreemkv::Halt::new();
    halt.cancel();
    let got = check_prescanned(&fx.disc, &mut fx.source(), None, None, &[], Some(&halt));
    assert!(matches!(got, Err(Error::Halted)), "{got:?}");
}

// A title key file is 2480 bytes: one far larger is none, and is never read.
#[test]
fn an_oversized_title_key_file_is_not_read() {
    use libfreemkv::SectorSource;
    let mut fx = bd_image(&[Some(K1)], 1);
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("disc");
    fx.write_folder(&folder);
    std::fs::write(folder.join("AACS/VTKF000.AACS"), vec![0x5A; 1 << 20]).unwrap();
    let mut r = libfreemkv::DirImage::open(&folder).unwrap();
    fx.disc.capacity_sectors = r.capacity_sectors();
    fx.disc.aacs.as_mut().unwrap().disc_hash = "0".repeat(40);
    let fs = libfreemkv::read_filesystem(&mut r).unwrap();
    let (lba, sectors) = fs.file_extents(&mut r, "/AACS/VTKF000.AACS").unwrap()[0];
    let mut r = Probe {
        inner: r,
        anchor_reads: 0,
        fail: Some((lba, lba + sectors)),
    };
    let err = check_prescanned(&fx.disc, &mut r, None, None, &[], None).unwrap_err();
    assert!(
        matches!(
            err,
            Error::MapfileInvalid {
                kind: "disc-mismatch"
            }
        ),
        "{err:?}"
    );
}
