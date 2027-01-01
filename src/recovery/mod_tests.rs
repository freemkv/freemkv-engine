use super::*;

// The image guard is ONE definition used by copy, sweep and patch — these
// pin the two questions each used to ask via disagreeing hand-written
// comparisons (copy: equality, sweep: "shorter than", patch: nothing).
#[test]
fn only_an_image_shorter_than_its_map_is_short() {
    let exact = ImageState {
        len: 4096,
        want: 4096,
    };
    assert!(!exact.is_short(), "the right length is not short");

    let short = ImageState {
        len: 2048,
        want: 4096,
    };
    assert!(short.is_short(), "this is the case that invents good data");

    // A longer file holds all its map describes; only a shorter one would invent good data.
    let long = ImageState {
        len: 8192,
        want: 4096,
    };
    assert!(!long.is_short());
}

/// A missing file reports length 0 rather than erroring: absent is exactly
/// as inconsistent with a mapfile claiming progress as empty is, and both
/// self-heal the same way.
#[test]
fn image_state_treats_a_missing_file_as_zero_length() {
    let dir = std::env::temp_dir().join(format!("fmkv-imgstate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let absent = dir.join("not-here.iso");
    let _ = std::fs::remove_file(&absent);

    let st = image_state(&absent, 4096).expect("a missing image is not an error");
    assert_eq!(st.len, 0);
    assert!(st.is_short(), "absent must read as short, not as intact");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Measured against the real file, not a guess.
#[test]
fn image_state_measures_the_file_on_disk() {
    let dir = std::env::temp_dir().join(format!("fmkv-imgstate-len-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("short.iso");
    std::fs::write(&f, vec![0u8; 2048]).unwrap();

    assert!(image_state(&f, 4096).unwrap().is_short());
    assert!(!image_state(&f, 2048).unwrap().is_short());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_block_device_must_take_its_sync_and_the_null_device_need_not() {
    use std::io::Write as _;
    use std::os::unix::fs::FileTypeExt as _;
    assert!(!output_must_sync(std::fs::metadata("/dev/null")));
    let file = tempfile::NamedTempFile::new().unwrap();
    assert!(output_must_sync(std::fs::metadata(file.path())));
    let device = std::fs::read_dir("/dev")
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.file_type().is_block_device()));
    // Written to the handle, not `eprintln!`: the test harness would swallow it.
    let mut log = std::io::stderr();
    let Some(device) = device else {
        let _ = writeln!(
            log,
            "block device sync test: NOT RUN, no block device in /dev"
        );
        return;
    };
    let _ = writeln!(log, "block device sync test: ran on {}", device.display());
    assert!(output_must_sync(std::fs::metadata(&device)), "{device:?}");
}
