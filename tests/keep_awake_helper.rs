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

// A stand-in for the inhibit tool `name`: logs its name and first argument, then for a `--what=`
// in `takes` runs its command (pid in `held`), as the tool does once logind gives the lock; for
// one in `hangs` never answers (pid in `hung`); else refuses.
fn stand_in(dir: &Path, name: &str, takes: &str, hangs: &str) {
    let at = dir.display();
    let script = format!(
        r#"#!/bin/sh
echo "{name} $1" >> '{at}/calls'
case "$1" in
{takes}) ;;
{hangs}) echo $$ > '{at}/hung'; exec sleep 30 ;;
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

// The pid a stand-in wrote to `file` ("held" or "hung"), once it has.
fn pid_in(dir: &Path, file: &str) -> Option<u32> {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if let Ok(held) = std::fs::read_to_string(dir.join(file))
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

// Whether `done` comes true within 5 s.
fn soon(done: impl Fn() -> bool) -> bool {
    let t0 = Instant::now();
    while !done() {
        if t0.elapsed() > Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

// A guard, which must not have waited for the helper: the rip starts at once, and the caller
// is back where it sees a Stop.
fn guard_at_once() -> KeepAwake {
    let t0 = Instant::now();
    let guard = KeepAwake::acquire();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "it held up the rip"
    );
    guard
}

#[test]
fn the_lock_lives_until_the_last_guard_drops() {
    if let Some(dir) = std::env::var_os(CASE) {
        let first = guard_at_once();
        let pid = pid_in(Path::new(&dir), "held").expect("the helper runs");
        let second = guard_at_once();
        drop(first);
        assert!(alive(pid), "released while a guard lives");
        drop(second);
        assert!(soon(|| !alive(pid)), "the last guard left its helper");
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    stand_in(dir.path(), "systemd-inhibit", "--what=*", "none");
    let calls = run_case("the_lock_lives_until_the_last_guard_drops", dir.path());
    assert_eq!(calls, ["systemd-inhibit --what=sleep:idle"]);
}

// A helper that starts and then exits holds nothing: the weaker lock is asked next, then the
// other tool. The first that really holds it is kept.
#[test]
fn a_helper_that_does_not_hold_the_lock_is_passed_over() {
    const NAME: &str = "a_helper_that_does_not_hold_the_lock_is_passed_over";
    let all = [
        "systemd-inhibit --what=sleep:idle",
        "systemd-inhibit --what=idle",
        "elogind-inhibit --what=sleep:idle",
        "elogind-inhibit --what=idle",
    ];
    if let Some(dir) = std::env::var_os(CASE) {
        let dir = Path::new(&dir);
        let guard = guard_at_once();
        if dir.join("refused").exists() {
            let calls = || std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
            assert!(soon(|| calls().lines().count() == all.len()));
            return;
        }
        let pid = pid_in(dir, "held").expect("a helper holds the lock");
        assert!(alive(pid));
        drop(guard);
        assert!(soon(|| !alive(pid)));
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    for (case, systemd, elogind, want) in [
        ("idle only", "--what=idle", "--what=*", &all[..2]),
        ("next tool", "none", "--what=*", &all[..3]),
        ("all refuse", "none", "none", &all[..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        stand_in(dir.path(), "systemd-inhibit", systemd, "none");
        stand_in(dir.path(), "elogind-inhibit", elogind, "none");
        if case == "all refuse" {
            std::fs::write(dir.path().join("refused"), b"").unwrap();
        }
        assert_eq!(run_case(NAME, dir.path()), want, "{case}");
    }
}

// A helper that never answers holds up nobody, neither this guard nor another rip's, and is
// given up as a whole after about a second: no second try with it, nothing left running.
#[test]
fn a_helper_that_never_answers_is_given_up() {
    if let Some(dir) = std::env::var_os(CASE) {
        let dir = Path::new(&dir);
        let guard = guard_at_once();
        let t0 = Instant::now();
        drop(guard_at_once());
        assert!(t0.elapsed() < Duration::from_millis(500), "a drop waited");
        let pid = pid_in(dir, "hung").expect("the helper hangs");
        assert!(soon(|| !alive(pid)), "the hung helper was left running");
        // Time for a further call, if one were made.
        std::thread::sleep(Duration::from_millis(300));
        drop(guard);
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    stand_in(dir.path(), "systemd-inhibit", "none", "--what=*");
    stand_in(dir.path(), "elogind-inhibit", "none", "--what=*");
    let calls = run_case("a_helper_that_never_answers_is_given_up", dir.path());
    assert_eq!(calls, ["systemd-inhibit --what=sleep:idle"]);
}
