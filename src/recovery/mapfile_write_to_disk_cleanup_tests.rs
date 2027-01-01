use super::*;

fn tmp_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".tmp");
    PathBuf::from(s)
}

// R1/M2: an abandoned (disowned) writer paused mid-write, then the resumed owner of the
// same path writes. The stale snapshot must never reach the path, whichever runs first.
#[test]
fn a_disowned_writer_cannot_clobber_the_resumed_owners_mapfile() {
    use std::sync::mpsc;
    use std::time::Duration;
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("race.mapfile");
    let mut stale = Mapfile::create(&path, 4096, "abandoned-pass").unwrap();
    stale.record(0, 2048, SectorStatus::Unreadable).unwrap();
    let disown = stale.disown_handle();

    let (at_tx, at_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    WRITE_HOOKS.lock().unwrap().push((
        path.clone(),
        HookAt::TmpBuffered,
        Box::new(move || {
            at_tx.send(()).unwrap();
            let _ = go_rx.recv();
        }),
    ));
    let abandoned = std::thread::spawn(move || stale.flush());
    at_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the abandoned writer never reached the hook");
    let tmp = tmp_of(&path);
    assert_eq!(
        std::fs::metadata(&tmp).unwrap().len(),
        0,
        "fixture: still buffered"
    );

    // The stop disowns it; the resume builds a fresh mapfile on the same path.
    disown.disown();
    let owner_path = path.clone();
    let owner = std::thread::spawn(move || {
        Mapfile::create(&owner_path, 4096, "resumed-pass").map(|m| m.total_size())
    });
    let waited = std::time::Instant::now();
    while !owner.is_finished() && waited.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(5));
    }
    go_tx.send(()).unwrap();
    abandoned
        .join()
        .unwrap()
        .expect("a disowned flush reports success");
    assert_eq!(owner.join().unwrap().expect("the owner's write"), 4096);

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("Created by resumed-pass") && !text.contains("abandoned-pass"),
        "the abandoned writer's stale snapshot reached the resumed owner's mapfile:\n{text}"
    );
    assert_eq!(Mapfile::load(&path).unwrap().stats().bytes_unreadable, 0);
    assert!(!tmp.exists(), "no tmp left behind");
}

// M2: the abandoned writer passed its disowned check and stalls before its rename while
// the resumed owner writes. The owner must wait for that rename, not race it.
#[test]
fn a_resumed_owner_waits_for_a_stalled_disowned_rename() {
    use std::sync::mpsc;
    use std::time::Duration;
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("rename-race.mapfile");
    let mut stale = Mapfile::create(&path, 4096, "abandoned-pass").unwrap();
    stale.record(0, 2048, SectorStatus::Unreadable).unwrap();
    let disown = stale.disown_handle();

    let pause = |at: HookAt| {
        let (at_tx, at_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let hook: Box<dyn FnOnce() + Send> = Box::new(move || {
            let _ = at_tx.send(());
            let _ = go_rx.recv();
        });
        WRITE_HOOKS.lock().unwrap().push((path.clone(), at, hook));
        (at_rx, go_tx)
    };
    let (a_at, a_go) = pause(HookAt::PreRename);
    let abandoned = std::thread::spawn(move || stale.flush());
    a_at.recv_timeout(Duration::from_secs(30))
        .expect("the abandoned writer never reached its rename");
    disown.disown();

    let (b_at, b_go) = pause(HookAt::PreRename);
    let owner_path = path.clone();
    let owner = std::thread::spawn(move || {
        Mapfile::create(&owner_path, 4096, "resumed-pass").map(|m| m.total_size())
    });
    // Without the lock the owner reaches its own rename; with it, it waits on the lock.
    let _ = b_at.recv_timeout(Duration::from_millis(500));
    a_go.send(()).unwrap();
    abandoned.join().unwrap().expect("the abandoned rename");
    b_go.send(()).unwrap();
    assert_eq!(owner.join().unwrap().expect("the owner's write"), 4096);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("Created by resumed-pass"), "{text}");
    assert!(!tmp_of(&path).exists(), "no tmp left behind");
}

// M27: a bare relative mapfile name syncs the current directory, not `""` (ENOENT).
#[test]
fn a_relative_mapfile_syncs_the_current_directory() {
    for p in ["rel.mapfile", "sub/rel.mapfile", "/abs/rel.mapfile"] {
        let dir = parent_dir(Path::new(p)).unwrap();
        assert!(!dir.as_os_str().is_empty(), "{p}");
    }
    let dir = parent_dir(Path::new("rel.mapfile")).unwrap();
    libfreemkv::io::fsync::dir_checked(dir).expect("fsync the current directory");
}

// N2: a symlink planted at the predictable tmp name is replaced, never written through.
#[cfg(unix)]
#[test]
fn a_symlink_planted_at_the_tmp_name_is_not_followed() {
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("m.mapfile");
    let victim = td.path().join("victim");
    std::fs::write(&victim, b"precious").unwrap();
    std::os::unix::fs::symlink(&victim, tmp_of(&path)).unwrap();
    Mapfile::create(&path, 4096, "test").unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(
        meta.file_type().is_file(),
        "the mapfile must be a regular file"
    );
    assert_eq!(Mapfile::load(&path).unwrap().total_size(), 4096);
}

// A failed write must not leave `<path>.tmp` behind: every `?` between
// `File::create(&tmp)` and the final `rename` used to orphan the tmp file.
// Reachable via a directory sitting on the destination name (rename fails).
#[test]
fn a_failed_write_does_not_orphan_the_tmp_file() {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path();

    // Occupy the mapfile's own name with a non-empty DIRECTORY, so the
    // rename at the end of `write_to_disk` cannot succeed.
    let path = dir.join("m.mapfile");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("occupied"), b"x").unwrap();

    // `create` writes eagerly, so this exercises the failing path.
    let res = Mapfile::create(&path, 4096, "test");
    assert!(res.is_err(), "expected the rename onto a directory to fail");

    let tmp = {
        let mut s = path.clone().into_os_string();
        s.push(".tmp");
        std::path::PathBuf::from(s)
    };
    assert!(
        !tmp.exists(),
        "a partially-written tmp was left behind at {tmp:?}"
    );
}

// Holds the next save of the mapfile at `path` (a slow or hung share) until the returned
// sender is dropped.
fn stall_the_next_save(path: &Path) -> std::sync::mpsc::Sender<()> {
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let hold: Box<dyn FnOnce() + Send> = Box::new(move || {
        let _ = wait.recv();
    });
    let hook = (path.to_path_buf(), HookAt::TmpBuffered, hold);
    WRITE_HOOKS.lock().unwrap().push(hook);
    go
}

// Lets the abandoned consumer finish before its folder goes.
fn release(go: std::sync::mpsc::Sender<()>, map: &Path) {
    drop(go);
    let t0 = std::time::Instant::now();
    while abandoned_writer_alive(map) && t0.elapsed().as_secs() < 30 {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

const SECTOR: u64 = 2048;

// A 64-sector image and its saved mapfile: `rest` over `bad`, Finished elsewhere.
fn saved_image(iso: &Path, bad: &[(u64, u64)], rest: SectorStatus) -> PathBuf {
    std::fs::write(iso, vec![0u8; 64 * SECTOR as usize]).unwrap();
    let path = mapfile_path_for(iso);
    let mut map = Mapfile::create(&path, 64 * SECTOR, "t").unwrap();
    map.record(0, 64 * SECTOR, SectorStatus::Finished).unwrap();
    for &(at, n) in bad {
        map.record(at * SECTOR, n * SECTOR, rest).unwrap();
    }
    map.flush().unwrap();
    path
}

// Serves every read after `each`, running `on_read` first.
struct Clean<F> {
    each: std::time::Duration,
    on_read: F,
}

impl<F: FnMut() + Send> libfreemkv::SectorSource for Clean<F> {
    fn read_sectors(
        &mut self,
        _lba: u32,
        count: u16,
        buf: &mut [u8],
        _recovery: bool,
    ) -> libfreemkv::Result<usize> {
        std::thread::sleep(self.each);
        (self.on_read)();
        let n = count as usize * SECTOR as usize;
        buf[..n].fill(0x5A);
        Ok(n)
    }
    fn capacity_sectors(&self) -> u32 {
        64
    }
}

// A Stop whose consumer cannot save inside the teardown grace is still a Stop, with the counts
// of the map on disk: what was read since is read again, so it is not reported.
#[test]
fn a_stopped_sweep_that_cannot_save_in_time_reports_the_saved_counts() {
    let td = tempfile::tempdir().unwrap();
    let iso = td.path().join("slow-save.iso");
    let map = saved_image(&iso, &[(32, 32)], SectorStatus::NonTried);
    let flag = Arc::new(AtomicBool::new(false));
    let (stop, stalled) = (flag.clone(), map.clone());
    let mut go = None;
    let mut reader = Clean {
        each: Duration::ZERO,
        on_read: || {
            go.get_or_insert_with(|| stall_the_next_save(&stalled));
            stop.store(true, Ordering::SeqCst);
        },
    };
    let opts = crate::SweepOptions {
        resume: true,
        skip_on_error: true,
        batch_sectors: Some(32),
        halt: Some(flag),
        ..Default::default()
    };
    let disc = crate::recovery::sweep_contract_tests::disc(64);
    let r = crate::recovery::sweep(&disc, &mut reader, &iso, &opts);
    let saved = Mapfile::load(&map).unwrap().stats();
    release(go.expect("one read"), &map);
    let r = r.expect("a Stop is not a failure");
    assert!(r.halted && !r.complete, "{r:?}");
    assert_eq!(saved.bytes_good, 32 * SECTOR);
    assert_eq!(r.bytes_good, saved.bytes_good);
    assert_eq!(r.bytes_pending, saved.bytes_pending);
}

// The same for a patch pass: what it recovered since the last save is not reported.
#[test]
fn a_stopped_patch_that_cannot_save_in_time_reports_the_saved_counts() {
    let td = tempfile::tempdir().unwrap();
    let iso = td.path().join("slow-save-patch.iso");
    let bad: Vec<(u64, u64)> = (0..32).map(|i| (i * 2, 1)).collect();
    let map = saved_image(&iso, &bad, SectorStatus::NonTrimmed);
    let flag = Arc::new(AtomicBool::new(false));
    let (stop, stalled) = (flag.clone(), map.clone());
    let go = Mutex::new(None);
    // Stops once a recovered sector has reached the consumer's map.
    let events = |e: &libfreemkv::Event<'_>| {
        if let libfreemkv::Event::Pass(p) = e
            && p.bytes_good_total > 32 * SECTOR
        {
            let mut go = go.lock().unwrap();
            go.get_or_insert_with(|| stall_the_next_save(&stalled));
            stop.store(true, Ordering::SeqCst);
        }
    };
    let mut reader = Clean {
        each: Duration::from_millis(40),
        on_read: || {},
    };
    let opts = crate::PatchOptions::for_patch_pass(false, Some(&events), Some(flag));
    let disc = crate::recovery::sweep_contract_tests::disc(64);
    let r = crate::recovery::patch(&disc, &mut reader, &iso, &opts);
    let saved = Mapfile::load(&map).unwrap().stats();
    let go = go.lock().unwrap().take();
    release(go.expect("a tick after the first recovery"), &map);
    let r = r.expect("a Stop is not a failure");
    assert!(r.halted, "{r:?}");
    assert_eq!(saved.bytes_good, 32 * SECTOR);
    assert_eq!(r.bytes_good, saved.bytes_good);
    assert_eq!(r.bytes_pending, saved.bytes_pending);
    assert_eq!(r.bytes_recovered_this_pass, 0);
}

// The same wait when the owner spells the path another way.
#[test]
fn a_resumed_owner_waits_under_another_spelling() {
    use std::sync::mpsc;
    use std::time::Duration;
    let td = tempfile::tempdir().unwrap();
    let path = td.path().join("rename-race.mapfile");
    std::fs::create_dir(td.path().join("sub")).unwrap();
    let respelled = td.path().join("sub/../rename-race.mapfile");
    let mut stale = Mapfile::create(&path, 4096, "abandoned-pass").unwrap();
    stale.record(0, 2048, SectorStatus::Unreadable).unwrap();
    let disown = stale.disown_handle();

    let (at_tx, at_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    WRITE_HOOKS.lock().unwrap().push((
        path.clone(),
        HookAt::PreRename,
        Box::new(move || {
            let _ = at_tx.send(());
            let _ = go_rx.recv();
        }),
    ));
    let abandoned = std::thread::spawn(move || stale.flush());
    at_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the abandoned writer never reached its rename");
    disown.disown();

    let owner = std::thread::spawn(move || {
        Mapfile::create(&respelled, 4096, "resumed-pass").map(|m| m.total_size())
    });
    let waited = std::time::Instant::now();
    while !owner.is_finished() && waited.elapsed() < Duration::from_millis(500) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let overtook = owner.is_finished();
    go_tx.send(()).unwrap();
    let stale_result = abandoned.join().unwrap();
    let owned = owner.join().unwrap();
    assert!(!overtook, "the owner did not wait for the stalled rename");
    stale_result.expect("the abandoned rename");
    assert_eq!(owned.expect("the owner's write"), 4096);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("Created by resumed-pass"), "{text}");
}

// An abandoned consumer may publish its save between two reads of the saved figures: a
// Stop's counts must all come from one.
#[test]
fn a_stopped_pass_reports_the_counts_of_one_save() {
    use crate::recovery::sweep_contract_tests::{Labelled, disc};
    use std::sync::mpsc;
    use std::time::Duration;

    // On the pass's first log line, lets the held save land and waits for it.
    struct Release {
        go: Mutex<Option<mpsc::Sender<()>>>,
        map: PathBuf,
        old: Vec<u8>,
    }
    impl crate::sink::Sink for Release {
        fn log(&self, _level: crate::sink::Level, _msg: &str) {
            let Some(go) = self.go.lock().unwrap().take() else {
                return;
            };
            let _ = go.send(());
            let waited = Instant::now();
            while std::fs::read(&self.map).is_ok_and(|now| now == self.old)
                && waited.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            // The counts are published just after the rename.
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    let td = tempfile::tempdir().unwrap();
    let iso = td.path().join("stopped.iso");
    let d = disc(200);
    let path = d.mapfile_for(&iso);
    std::fs::write(&iso, vec![0u8; 200 * 2048]).unwrap();
    let mut map = Mapfile::create(&path, d.capacity_bytes, "t").unwrap();
    map.record(0, d.capacity_bytes, SectorStatus::Finished)
        .unwrap();
    map.record(100 * 2048, 2048, SectorStatus::NonTrimmed)
        .unwrap();
    map.add_blanked(40);
    map.flush().unwrap();
    drop(map);
    let old = std::fs::read(&path).unwrap();

    let (go_tx, go_rx) = mpsc::channel::<()>();
    WRITE_HOOKS.lock().unwrap().push((
        path.clone(),
        HookAt::PreRename,
        Box::new(move || {
            let _ = go_rx.recv_timeout(Duration::from_secs(60));
        }),
    ));
    let sink = Release {
        go: Mutex::new(Some(go_tx)),
        map: path,
        old,
    };
    let op = libfreemkv::Halt::new();
    let stop = op.clone();
    let mut reader = Labelled {
        label: b'A',
        sectors: 200,
        before: Box::new(move |_, _| {
            stop.cancel();
            None
        }),
    };
    let halt = crate::EngineHalt::new(&op, None).with_watched_sink(&sink);
    let opts = crate::PatchOptions::for_patch_pass(false, None, None);
    let out = crate::recovery::patch_titled(&d, &mut reader, &iso, &opts, &halt, None, None)
        .expect("a Stop is not an error");
    assert!(out.halted);
    assert_eq!(halt.blanked(), 40);
    assert_eq!(out.bytes_good, 199 * 2048);
}
