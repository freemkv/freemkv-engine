use super::*;
use crate::if_found;
use std::io::ErrorKind;

// NotFound is the only error meaning "no file yet"; every other error is UNKNOWN and must
// not be answered "missing": a fresh sweep would then truncate an image or keep another
// disc's mapfile.
#[test]
fn only_not_found_means_a_file_is_missing() {
    let err = |kind: ErrorKind| if_found::<()>(Err(kind.into()));
    assert!(err(ErrorKind::NotFound).unwrap().is_none());
    assert!(if_found(Ok(())).unwrap().is_some());
    for kind in [
        ErrorKind::PermissionDenied,
        ErrorKind::Other,
        ErrorKind::TimedOut,
        ErrorKind::InvalidInput,
    ] {
        assert!(
            err(kind).is_err(),
            "{kind:?} is not evidence that the file is absent"
        );
    }
}

/// And a real length comes through as itself, including zero.
#[test]
fn a_readable_image_reports_its_own_length() {
    let dir = tempfile::tempdir().unwrap();
    let len = |name: &str| {
        let meta = if_found(std::fs::metadata(dir.path().join(name))).unwrap();
        meta.map(|m| m.len())
    };
    std::fs::write(dir.path().join("empty.iso"), b"").unwrap();
    std::fs::write(dir.path().join("full.iso"), vec![0u8; 4096]).unwrap();
    assert_eq!(len("empty.iso"), Some(0), "empty is not absent");
    assert_eq!(len("full.iso"), Some(4096));
    assert_eq!(len("nope.iso"), None);
}

/// The default batch size is a mode decision, not a constant.
#[test]
fn the_sweep_batch_defaults_by_mode_and_format() {
    use libfreemkv::DiscFormat::*;

    // skip-on-error (multipass Pass 1): one physical ECC block (32 sectors on UHD, Blu-ray
    // and HD DVD, 16 on DVD), so one skipped batch loses exactly one ECC block.
    assert_eq!(sweep_batch_sectors(None, true, Uhd), 32);
    assert_eq!(sweep_batch_sectors(None, true, BluRay), 32);
    assert_eq!(sweep_batch_sectors(None, true, Dvd), 16);
    assert_eq!(sweep_batch_sectors(None, true, HdDvd), 32);

    // Clean sweep: the larger optical batch, regardless of format.
    assert_eq!(sweep_batch_sectors(None, false, Uhd), 60);
    assert_eq!(sweep_batch_sectors(None, false, Dvd), 60);

    // An explicit request wins in either mode.
    assert_eq!(sweep_batch_sectors(Some(7), true, Uhd), 7);
    assert_eq!(sweep_batch_sectors(Some(7), false, Uhd), 7);

    // Zero is clamped: a zero batch makes block_bytes zero, so `pos` never
    // advances and the producer spins forever.
    assert_eq!(sweep_batch_sectors(Some(0), true, Uhd), 1);
    assert_eq!(sweep_batch_sectors(Some(0), false, Dvd), 1);
}
