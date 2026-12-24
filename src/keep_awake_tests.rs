use super::{Holds, KeepAwake};
use std::cell::Cell;
use std::rc::Rc;

// Stands in for an OS lock: counts how many are alive.
struct Fake(Rc<Cell<usize>>);

impl Fake {
    fn new(live: &Rc<Cell<usize>>) -> Option<Self> {
        live.set(live.get() + 1);
        Some(Fake(live.clone()))
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

#[test]
fn the_first_guard_starts_the_lock_and_the_last_releases_it() {
    let live = Rc::new(Cell::new(0));
    let starts = Cell::new(0);
    let mut holds = Holds::new();
    let enter = |holds: &mut Holds<Fake>| {
        if let Some(turn) = holds.enter() {
            starts.set(starts.get() + 1);
            assert!(holds.started(turn, Fake::new(&live)).is_none(), "kept");
        }
    };

    enter(&mut holds);
    enter(&mut holds);
    enter(&mut holds);
    assert_eq!(starts.get(), 1, "nested guards share one OS lock");
    assert_eq!(live.get(), 1);

    drop(holds.exit());
    drop(holds.exit());
    assert_eq!(live.get(), 1, "held while any guard lives");
    assert!(holds.holding());

    drop(holds.exit());
    assert_eq!(live.get(), 0, "the last guard releases it");
    assert!(!holds.holding());

    enter(&mut holds);
    assert_eq!(starts.get(), 2, "a later guard starts a fresh lock");
    drop(holds.exit());
    assert_eq!(live.get(), 0);
}

// The lock is started in the background: one that arrives after its guards left is handed back
// to be released, also when a later guard is waiting for its own.
#[test]
fn a_lock_that_arrives_late_is_not_kept() {
    let live = Rc::new(Cell::new(0));
    let mut holds = Holds::new();
    let first = holds.enter().unwrap();
    assert!(holds.exit().is_none(), "nothing arrived yet");
    drop(holds.started(first, Fake::new(&live)));
    assert_eq!(live.get(), 0);

    let gone = holds.enter().unwrap();
    assert!(holds.exit().is_none());
    let waiting = holds.enter().unwrap();
    drop(holds.started(gone, Fake::new(&live)));
    assert!(!holds.holding(), "the earlier guard's lock");
    assert!(holds.started(waiting, Fake::new(&live)).is_none());
    assert!(holds.holding());
    drop(holds.exit());
    assert_eq!(live.get(), 0);
}

#[test]
fn a_refused_lock_still_counts_guards() {
    let mut holds: Holds<Fake> = Holds::new();
    let turn = holds.enter().expect("the first guard starts the lock");
    assert!(holds.started(turn, None).is_none());
    assert_eq!(holds.enter(), None, "only the first guard starts the lock");
    assert_eq!(holds.holders(), 2);
    assert!(holds.exit().is_none());
    assert!(holds.exit().is_none());
    assert_eq!(holds.holders(), 0);
}

#[test]
fn an_extra_exit_never_underflows() {
    let mut holds: Holds<Fake> = Holds::new();
    assert!(holds.exit().is_none());
    assert_eq!(holds.holders(), 0);
}

#[test]
fn the_public_guard_acquires_and_releases_without_an_os_lock_in_tests() {
    let a = KeepAwake::acquire();
    let b = KeepAwake::acquire();
    assert_eq!(format!("{a:?}"), "KeepAwake");
    drop(a);
    drop(b);
}

// Every long-running entry point holds a guard; a refactor must not drop one silently.
// The binding is named: `let _ =` would release the guard at once.
#[test]
fn every_long_running_entry_point_holds_a_guard() {
    for (file, src, entry) in [
        ("plan.rs", include_str!("plan.rs"), "pub fn run_with("),
        ("run.rs", include_str!("run.rs"), "pub fn recover_to_iso("),
        (
            "multipass.rs",
            include_str!("multipass.rs"),
            "pub(crate) fn recover(",
        ),
        ("mux.rs", include_str!("mux.rs"), "fn title_loop<F>("),
        ("mux.rs", include_str!("mux.rs"), "pub fn mux_title("),
        (
            "extract.rs",
            include_str!("extract.rs"),
            "pub fn extract_tree_with(",
        ),
        (
            "remux.rs",
            include_str!("remux.rs"),
            "fn mux_image_titles_then(",
        ),
        ("remux.rs", include_str!("remux.rs"), "fn remux_opening("),
        (
            "recovery/mod.rs",
            include_str!("recovery/mod.rs"),
            "pub(crate) fn copy_titled(",
        ),
        (
            "recovery/mod.rs",
            include_str!("recovery/mod.rs"),
            "pub(crate) fn sweep_titled(",
        ),
        (
            "recovery/patch.rs",
            include_str!("recovery/patch.rs"),
            "pub(crate) fn patch_titled(",
        ),
    ] {
        let body = src
            .split_once(entry)
            .unwrap_or_else(|| panic!("{file}: {entry} is defined"))
            .1
            .split_once("\n}\n")
            .unwrap_or_else(|| panic!("{file}: {entry} body ends"))
            .0;
        assert!(
            body.contains("let _awake = crate::KeepAwake::acquire();"),
            "{file}: {entry} holds a KeepAwake"
        );
    }
}
