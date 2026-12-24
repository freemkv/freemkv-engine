//! `KeepAwake` on macOS against the real `caffeinate`: the crate's own unit tests never start
//! it, and a helper that refuses its arguments would leave only a debug line.
#![cfg(target_os = "macos")]

use freemkv_engine::KeepAwake;
use std::process::Command;
use std::time::{Duration, Instant};

const CAFFEINATE: &str = "/usr/bin/caffeinate";

// The running `caffeinate` children of this process: pid and command line.
fn helpers() -> Vec<(u32, String)> {
    let out = Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,command="])
        .output()
        .expect("ps runs");
    assert!(out.status.success(), "ps: {}", out.status);
    let me = std::process::id().to_string();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ours = fields.next()? == me;
            let command = fields.collect::<Vec<_>>().join(" ");
            (ours && command.starts_with(CAFFEINATE)).then_some((pid, command))
        })
        .collect()
}

// Whether `done` comes true within 5 s.
fn soon(done: impl Fn() -> bool) -> bool {
    let t0 = Instant::now();
    while !done() {
        if t0.elapsed() > Duration::from_secs(5) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn caffeinate_holds_off_idle_sleep_until_the_last_guard_drops() {
    if !std::path::Path::new(CAFFEINATE).exists() {
        eprintln!("skipped: this host has no {CAFFEINATE}");
        return;
    }
    let first = KeepAwake::acquire();
    assert!(soon(|| helpers().len() == 1), "no caffeinate was started");
    let started = helpers();
    // One that refuses its arguments is gone by now.
    std::thread::sleep(Duration::from_millis(300));
    let second = KeepAwake::acquire();
    drop(first);
    assert_eq!(
        helpers(),
        started,
        "held while a guard lives, by one helper"
    );
    let want = format!("{CAFFEINATE} -i -w {}", std::process::id());
    assert_eq!(started[0].1, want);
    drop(second);
    assert!(soon(|| helpers().is_empty()), "the last guard left it");
}
