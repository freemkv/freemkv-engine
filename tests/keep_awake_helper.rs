//! `KeepAwake` on Linux against stand-ins for `systemd-inhibit` and `elogind-inhibit`. Each
//! case runs in a child process whose `PATH` finds the stand-ins first: the crate's own unit
//! tests never start a helper.
#![cfg(target_os = "linux")]

use freemkv_engine::KeepAwake;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

// Set for the child process: the folder its stand-ins live in.
const CASE: &str = "FREEMKV_TEST_KEEP_AWAKE";

// One case at a time: a fork elsewhere while a stand-in is being written makes it "text file
// busy" for a moment.
static ONE: Mutex<()> = Mutex::new(());

// A stand-in for the inhibit tool `name`. It logs its name and first argument, then does as
// logind answers: takes the lock for a `--what=` in `takes` (runs the command it was given,
// under the pid it writes to `held`), never answers for one in `hangs`, else refuses.
fn stand_in(dir: &Path, name: &str, takes: &str, hangs: &str) {
    let at = dir.display();
    let script = format!(
        r#"#!/bin/sh
echo "{name} $1" >> '{at}/calls'
case "$1" in
{takes}) ;;
{hangs}) exec sleep 30 ;;
*) exit 1 ;;
esac
while case "$1" in --*) true ;; *) false ;; esac; do shift; done
echo $$ > '{at}/held'
exec "$@"
"#
    );
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

// Runs the test `name` again as a child that finds the stand-ins in `dir`, and returns the
// helper calls it made.
fn run_case(name: &str, dir: &Path) -> Vec<String> {
    let path = std::env::var("PATH").unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("PATH", format!("{}:{path}", dir.display()))
        .env(CASE, dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    calls.lines().map(str::to_string).collect()
}

// The pid of the helper holding the lock, once it has written it.
fn holder(dir: &Path) -> Option<u32> {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if let Ok(held) = std::fs::read_to_string(dir.join("held"))
            && let Ok(pid) = held.trim().parse()
        {
            return Some(pid);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn the_lock_lives_until_the_last_guard_drops() {
    if let Some(dir) = std::env::var_os(CASE) {
        let first = KeepAwake::acquire();
        let pid = holder(Path::new(&dir)).expect("the helper runs");
        let second = KeepAwake::acquire();
        drop(first);
        assert!(alive(pid), "released while a guard lives");
        drop(second);
        assert!(!alive(pid), "the last guard left its helper running");
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    stand_in(dir.path(), "systemd-inhibit", "--what=*", "none");
    let calls = run_case("the_lock_lives_until_the_last_guard_drops", dir.path());
    assert_eq!(calls, ["systemd-inhibit --what=sleep:idle"]);
}

// A helper that starts and then exits holds nothing: the weaker lock is asked next, then the
// other tool. The first that really holds it is kept, and a helper that never answers does
// not hold up the rip.
#[test]
fn a_helper_that_does_not_hold_the_lock_is_passed_over() {
    if let Some(dir) = std::env::var_os(CASE) {
        let dir = Path::new(&dir);
        let t0 = Instant::now();
        let guard = KeepAwake::acquire();
        assert!(t0.elapsed() < Duration::from_secs(10), "it held up the rip");
        if dir.join("refused").exists() {
            return;
        }
        let pid = holder(dir).expect("a helper holds the lock");
        assert!(alive(pid));
        drop(guard);
        assert!(!alive(pid));
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let both = [
        "systemd-inhibit --what=sleep:idle",
        "systemd-inhibit --what=idle",
    ];
    let all = [
        both[0],
        both[1],
        "elogind-inhibit --what=sleep:idle",
        "elogind-inhibit --what=idle",
    ];
    for (case, systemd, elogind, want) in [
        (
            "idle only",
            ("--what=idle", "none"),
            ("--what=*", "none"),
            &both[..],
        ),
        (
            "next tool",
            ("none", "none"),
            ("--what=*", "none"),
            &all[..3],
        ),
        (
            "no answer",
            ("none", "--what=*"),
            ("--what=*", "none"),
            &all[..3],
        ),
        ("all refuse", ("none", "none"), ("none", "none"), &all[..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        stand_in(dir.path(), "systemd-inhibit", systemd.0, systemd.1);
        stand_in(dir.path(), "elogind-inhibit", elogind.0, elogind.1);
        if case == "all refuse" {
            std::fs::write(dir.path().join("refused"), b"").unwrap();
        }
        let calls = run_case(
            "a_helper_that_does_not_hold_the_lock_is_passed_over",
            dir.path(),
        );
        assert_eq!(calls, want, "{case}");
    }
}
