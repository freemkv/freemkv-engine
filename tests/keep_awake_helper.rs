//! `KeepAwake` on Linux against stand-ins for `systemd-inhibit` and `elogind-inhibit`. Each
//! case runs in a child process whose `PATH` finds the stand-ins first: the crate's own unit
//! tests never start a helper.
#![cfg(target_os = "linux")]

use freemkv_engine::KeepAwake;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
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
    stand_in_that_asks(dir, name, takes, hangs, "none");
}

// [`stand_in`], as systemd 257 and later for an `asks` other than "none": it lists and takes
// `--no-ask-password`, and without it waits for a password for a `--what=` in `asks`. An
// older tool refuses the option. A `--help` is not logged as a call. Each call's
// `--no-ask-password` (1 or 0) goes to `quiet`.
fn stand_in_that_asks(dir: &Path, name: &str, takes: &str, hangs: &str, asks: &str) {
    let at = dir.display();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = --help ]; then
    [ -e '{at}/slow-help' ] && exec sleep 30
    [ -e '{at}/late-help' ] && sleep 0.6
    [ '{asks}' = none ] || echo '     --no-ask-password    Do not attempt interactive authorization'
    exit 0
fi
echo "{name} $1" >> '{at}/calls'
case " $* " in *' --no-ask-password '*) quiet=1 ;; *) quiet=0 ;; esac
echo "$quiet" >> '{at}/quiet'
[ "$quiet" = 1 ] && [ '{asks}' = none ] && exit 1
wait_for_ever() {{ echo $$ >> '{at}/hung'; exec sleep 30; }}
case "$1" in
{takes}) ;;
{hangs}) wait_for_ever ;;
{asks}) [ "$quiet" = 1 ] && exit 1; wait_for_ever ;;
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

// Runs the test `name` again as a child that finds the stand-ins in `dir`.
fn child(name: &str, dir: &Path) -> std::process::Output {
    let path = std::env::var("PATH").unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("PATH", format!("{}:{path}", dir.display()))
        .env(CASE, dir)
        .output()
        .unwrap()
}

// [`child`], which must succeed, and the helper calls it made.
fn run_case(name: &str, dir: &Path) -> Vec<String> {
    let out = child(name, dir);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
    calls.lines().map(str::to_string).collect()
}

// The pid the stand-in that took the lock wrote to `held`, once it has.
fn held_pid(dir: &Path) -> Option<u32> {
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
        let pid = held_pid(Path::new(&dir)).expect("the helper runs");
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
        let pid = held_pid(dir).expect("a helper holds the lock");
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

// systemd 257 and later answer the full request over SSH with a password prompt, not a
// refusal, unless told not to ask. Neither that nor a request that hangs for another reason
// may cost the idle lock, which every user may take.
#[test]
fn the_idle_lock_is_taken_where_the_full_one_asks_or_hangs() {
    const NAME: &str = "the_idle_lock_is_taken_where_the_full_one_asks_or_hangs";
    const FULL: &str = "--what=sleep:idle";
    if let Some(dir) = std::env::var_os(CASE) {
        let guard = guard_at_once();
        let pid = held_pid(Path::new(&dir)).expect("a helper holds the idle lock");
        assert!(alive(pid));
        drop(guard);
        assert!(soon(|| !alive(pid)));
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    for (case, hangs, asks) in [("asks", "none", FULL), ("hangs", FULL, "none")] {
        let dir = tempfile::tempdir().unwrap();
        stand_in_that_asks(dir.path(), "systemd-inhibit", "--what=idle", hangs, asks);
        let calls = run_case(NAME, dir.path());
        let want = [
            "systemd-inhibit --what=sleep:idle",
            "systemd-inhibit --what=idle",
        ];
        assert_eq!(calls, want, "{case}");
        let waited = dir.path().join("hung").exists();
        assert_eq!(waited, case == "hangs", "{case}: a password was asked for");
    }
}

// A tool whose `--help` does not answer in time is still asked for the full lock, in the way
// that cannot prompt.
#[test]
fn a_slow_help_does_not_cost_the_full_lock() {
    const NAME: &str = "a_slow_help_does_not_cost_the_full_lock";
    if let Some(dir) = std::env::var_os(CASE) {
        let _guard = guard_at_once();
        held_pid(Path::new(&dir)).expect("a helper holds the lock");
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let full = "--what=sleep:idle";
    stand_in_that_asks(dir.path(), "systemd-inhibit", "--what=*", "none", full);
    std::fs::write(dir.path().join("slow-help"), b"").unwrap();
    let calls = run_case(NAME, dir.path());
    assert_eq!(calls, ["systemd-inhibit --what=sleep:idle"]);
    let quiet = std::fs::read_to_string(dir.path().join("quiet")).unwrap();
    assert_eq!(quiet, "1\n", "asked in the way that cannot prompt");
}

// An older tool, whose first start takes a while on a slow disk, does not know the option that
// keeps newer ones from asking. It is still waited for and asked for the full lock without it.
#[test]
fn an_older_tool_that_answers_late_gives_the_full_lock() {
    const NAME: &str = "an_older_tool_that_answers_late_gives_the_full_lock";
    if let Some(dir) = std::env::var_os(CASE) {
        let _guard = guard_at_once();
        held_pid(Path::new(&dir)).expect("a helper holds the lock");
        return;
    }
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    stand_in(dir.path(), "systemd-inhibit", "--what=*", "none");
    std::fs::write(dir.path().join("late-help"), b"").unwrap();
    let calls = run_case(NAME, dir.path());
    assert_eq!(calls, ["systemd-inhibit --what=sleep:idle"]);
}

// A crash runs no destructor: the helper must end by itself, or the host could not suspend
// until someone found it.
#[test]
fn a_crash_releases_the_lock() {
    const NAME: &str = "a_crash_releases_the_lock";
    if let Some(dir) = std::env::var_os(CASE) {
        let _guard = guard_at_once();
        held_pid(Path::new(&dir)).expect("the helper runs");
        // `held` is written just before the helper says so: a crash in between would end it by
        // its broken pipe, whatever it runs afterwards.
        std::thread::sleep(Duration::from_millis(300));
        std::process::abort();
    }
    // An orphan no init reaps stays listed as a zombie, which holds nothing.
    let runs = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            let state = stat
                .rsplit_once(')')
                .map_or("", |(_, rest)| rest.trim_start());
            !state.starts_with('Z')
        })
    };
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    stand_in(dir.path(), "systemd-inhibit", "--what=*", "none");
    let out = child(NAME, dir.path());
    assert!(
        out.status.signal().is_some(),
        "the child crashes: {}{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let pid = held_pid(dir.path()).expect("the helper ran");
    let gone = soon(|| !runs(pid));
    if !gone {
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }
    assert!(gone, "the helper outlived the crash");
}

// A helper that never answers holds up nobody, neither this guard nor another rip's, and is
// given up as a whole after about a second: the next tool is not tried, nothing left running.
#[test]
fn a_helper_that_never_answers_is_given_up() {
    if let Some(dir) = std::env::var_os(CASE) {
        let dir = Path::new(&dir);
        let guard = guard_at_once();
        let t0 = Instant::now();
        drop(guard_at_once());
        assert!(t0.elapsed() < Duration::from_millis(500), "a drop waited");
        let hung = || -> Vec<u32> {
            let pids = std::fs::read_to_string(dir.join("hung")).unwrap_or_default();
            pids.lines().filter_map(|pid| pid.parse().ok()).collect()
        };
        assert!(soon(|| hung().len() == 2), "each lock is asked for once");
        assert!(
            soon(|| !hung().into_iter().any(alive)),
            "a hung helper was left running"
        );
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
    let want = [
        "systemd-inhibit --what=sleep:idle",
        "systemd-inhibit --what=idle",
    ];
    assert_eq!(calls, want);
}
