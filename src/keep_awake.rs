//! Keeps the host from idle-sleeping while the engine reads a disc or writes a rip
//! (freemkv#115). A sleep mid-rip loses the drive session and ruins the output. Every
//! long-running entry point holds a [`KeepAwake`] for its duration, and a front end may hold
//! its own across several calls. Guards are counted process-wide: the first asks the OS, the
//! last to drop releases it, and a crash releases it too. The display may still turn off.
//!
//! - Linux: a `systemd-inhibit` (or `elogind-inhibit`) `sleep:idle` block lock, held by a
//!   child. Desktops suspend on idle by asking for a suspend, which an `idle` lock alone does
//!   not hold off; so a suspend the user asks for is held off too. Where logind refuses the
//!   pair (no active seat session, as over SSH), `idle` alone.
//! - macOS: `caffeinate -i -w <pid>`. Windows: `SetThreadExecutionState(ES_CONTINUOUS |
//!   ES_SYSTEM_REQUIRED)` on a thread kept for the guard's life. Both hold off idle sleep only.
//!
//! It is best effort, and asked for in the background so the rip never waits: if the OS
//! mechanism is missing, refuses or does not answer in time, a debug line is logged.

use std::sync::{Mutex, PoisonError};

/// While any `KeepAwake` is alive, the host is asked not to idle-sleep.
#[must_use = "the host may sleep as soon as the guard is dropped"]
pub struct KeepAwake(());

impl KeepAwake {
    /// Hold off idle sleep until the returned guard (and every other live guard) drops.
    pub fn acquire() -> Self {
        let turn = lock().enter();
        if let Some(turn) = turn {
            start(turn);
        }
        KeepAwake(())
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // Release the OS lock outside the mutex: stopping a child or joining a thread
        // must not block another guard's acquire.
        let released = lock().exit();
        drop(released);
    }
}

impl std::fmt::Debug for KeepAwake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeepAwake")
    }
}

static HOLDS: Mutex<Holds<os::Inhibitor>> = Mutex::new(Holds::new());

fn lock() -> std::sync::MutexGuard<'static, Holds<os::Inhibitor>> {
    // The count is a plain integer: a panic elsewhere cannot leave it half-updated.
    HOLDS.lock().unwrap_or_else(PoisonError::into_inner)
}

// Asks the OS for the lock of `turn` on a thread of its own: a helper can be slow to answer,
// and neither the rip, a Stop nor another guard may wait for it.
fn start(turn: u64) {
    // Tests stay hermetic: no child processes or OS power requests from the suite.
    if cfg!(test) {
        return;
    }
    let asked = std::thread::Builder::new()
        .name("freemkv-keep-awake-start".into())
        .spawn(move || {
            let inhibitor = os::start();
            let line = match inhibitor.is_some() {
                true => "holding off idle sleep",
                false => "could not hold off idle sleep on this host",
            };
            tracing::debug!(target: "freemkv::power", "{line}");
            // Dropped here, outside the mutex, when its guards are already gone.
            let late = lock().started(turn, inhibitor);
            drop(late);
        });
    if let Err(e) = asked {
        tracing::debug!(target: "freemkv::power", "keep-awake start: {e}");
    }
}

/// The guard count and the OS lock it owns while the count is above zero.
pub(crate) struct Holds<I> {
    holders: usize,
    // How often the count has left zero: which guards a started lock was asked for.
    turn: u64,
    inhibitor: Option<I>,
}

impl<I> Holds<I> {
    pub(crate) const fn new() -> Self {
        Holds {
            holders: 0,
            turn: 0,
            inhibitor: None,
        }
    }

    /// One more guard. The first gets a turn: the caller starts the OS lock and hands it to
    /// [`Holds::started`].
    pub(crate) fn enter(&mut self) -> Option<u64> {
        self.holders += 1;
        (self.holders == 1).then(|| {
            self.turn = self.turn.wrapping_add(1);
            self.turn
        })
    }

    /// The OS lock started for `turn`, kept while that turn's guards live; else handed back for
    /// the caller to drop.
    pub(crate) fn started(&mut self, turn: u64, inhibitor: Option<I>) -> Option<I> {
        if self.holders == 0 || self.turn != turn {
            return inhibitor;
        }
        self.inhibitor = inhibitor;
        None
    }

    /// One guard fewer; the last hands back the OS lock for the caller to drop.
    pub(crate) fn exit(&mut self) -> Option<I> {
        self.holders = self.holders.saturating_sub(1);
        if self.holders == 0 {
            self.inhibitor.take()
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn holders(&self) -> usize {
        self.holders
    }

    #[cfg(test)]
    pub(crate) fn holding(&self) -> bool {
        self.inhibitor.is_some()
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod child {
    use std::process::{Child, Command, Stdio};

    /// A helper process that holds the OS lock until it is stopped.
    pub(crate) struct Inhibitor(pub(super) Child);

    impl Inhibitor {
        // The helper's output is `stdout`: what it says there, if anything, is read by `os`.
        pub(crate) fn spawn(cmd: &mut Command, stdout: Stdio) -> std::io::Result<Self> {
            cmd.stdin(Stdio::piped())
                .stdout(stdout)
                .stderr(Stdio::null())
                .spawn()
                .map(Inhibitor)
        }
    }

    impl Drop for Inhibitor {
        fn drop(&mut self) {
            // Close its stdin first (the Linux helper's `cat` ends on EOF), then stop
            // and reap it. Either error means it already exited.
            drop(self.0.stdin.take());
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    pub(super) use super::child::Inhibitor;

    // How long the helpers together may take: logind answers in milliseconds, and one that
    // waits (for a password, say) is not left running.
    const ANSWER: Duration = Duration::from_secs(1);

    pub(super) fn start() -> Option<Inhibitor> {
        let deadline = Instant::now() + ANSWER;
        for tool in ["systemd-inhibit", "elogind-inhibit"] {
            // Without an active seat session (SSH, a service) polkit refuses the `sleep` lock,
            // and with it the pair, but allows `idle` alone.
            for what in ["sleep:idle", "idle"] {
                match hold(tool, what, deadline) {
                    Ok(inhibitor) => return Some(inhibitor),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => {
                        tracing::debug!(target: "freemkv::power", "{tool} --what={what}: {e}");
                        if e.kind() == std::io::ErrorKind::TimedOut {
                            return None;
                        }
                    }
                }
            }
        }
        None
    }

    // `tool` holding the `what` lock. It runs its command only once it has the lock, so the
    // command's first output proves it; a refusal ends the output with nothing said.
    fn hold(tool: &str, what: &str, deadline: Instant) -> std::io::Result<Inhibitor> {
        let mut cmd = Command::new(tool);
        cmd.arg(format!("--what={what}")).args([
            "--who=freemkv",
            "--why=Ripping a disc",
            "--mode=block",
            // `cat` reads the pipe this process holds: if the process dies, the pipe closes,
            // `cat` exits and logind drops the lock.
            "sh",
            "-c",
            "echo held; exec cat",
        ]);
        let mut inhibitor = Inhibitor::spawn(&mut cmd, Stdio::piped())?;
        let mut out = inhibitor.0.stdout.take();
        let (said, answer) = mpsc::channel();
        // Not joined: it ends with the helper's output, at the latest when the helper is stopped.
        std::thread::Builder::new()
            .name("freemkv-keep-awake".into())
            .stack_size(crate::run::SMALL_STACK)
            .spawn(move || {
                let held = out
                    .as_mut()
                    .is_some_and(|out| out.read_exact(&mut [0]).is_ok());
                let _ = said.send(held);
            })?;
        match answer.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(true) => Ok(inhibitor),
            Ok(false) => Err(std::io::Error::other("the lock was refused")),
            Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    pub(super) use super::child::Inhibitor;

    pub(super) fn start() -> Option<Inhibitor> {
        // `-w`: caffeinate exits by itself when this process does.
        let mut cmd = Command::new("/usr/bin/caffeinate");
        cmd.arg("-i").arg("-w").arg(std::process::id().to_string());
        hold(&mut cmd)
            .map_err(|e| tracing::debug!(target: "freemkv::power", "caffeinate: {e}"))
            .ok()
    }

    // caffeinate says nothing when it holds: one still running after a moment is taken to.
    fn hold(cmd: &mut Command) -> std::io::Result<Inhibitor> {
        let mut inhibitor = Inhibitor::spawn(cmd, Stdio::null())?;
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(10));
            if let Some(status) = inhibitor.0.try_wait()? {
                return Err(std::io::Error::other(format!("exited at once ({status})")));
            }
        }
        Ok(inhibitor)
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod os {
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    fn set(flags: u32) -> bool {
        // SAFETY: takes a flags word by value, touches no memory of ours, and only
        // changes the calling thread's power request.
        unsafe { SetThreadExecutionState(flags) != 0 }
    }

    /// The request belongs to the thread that made it, so one thread holds it for the
    /// guard's whole life and clears it before exiting.
    pub(super) struct Inhibitor {
        stop: Option<mpsc::Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    pub(super) fn start() -> Option<Inhibitor> {
        let (stop, stopped) = mpsc::channel::<()>();
        let (ready, started) = mpsc::channel::<bool>();
        let thread = std::thread::Builder::new()
            .name("freemkv-keep-awake".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _ = ready.send(set(ES_CONTINUOUS | ES_SYSTEM_REQUIRED));
                // Returns once the sender drops.
                let _ = stopped.recv();
                set(ES_CONTINUOUS);
            })
            .map_err(|e| tracing::debug!(target: "freemkv::power", "keep-awake thread: {e}"))
            .ok()?;
        let inhibitor = Inhibitor {
            stop: Some(stop),
            thread: Some(thread),
        };
        // A refused request: stop the thread (via drop) and report nothing held.
        started.recv().unwrap_or(false).then_some(inhibitor)
    }

    impl Drop for Inhibitor {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod os {
    pub(super) struct Inhibitor;

    pub(super) fn start() -> Option<Inhibitor> {
        None
    }
}

#[cfg(test)]
#[path = "keep_awake_tests.rs"]
mod tests;
