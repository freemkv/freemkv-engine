//! Signs of life: progress rate limiting and the mtime beats a `<target>.lock` waiter watches.

use super::output_file;
use super::rio::RemuxIo;
use crate::engine_halt::EngineHalt;
use crate::sink::{Progress, Sink, Tap};
use libfreemkv::halt::WAIT_SLICE;
use std::path::PathBuf;
use std::time::{Duration, Instant};

// `mux`, given the sink the mux of `dest` reports to.
pub(super) fn with_mux_beat<R>(
    dest: &str,
    sink: &dyn Sink,
    halt: &EngineHalt<'_>,
    rio: &dyn RemuxIo,
    mux: impl FnOnce(&dyn Sink) -> R,
) -> R {
    let (path, timing, touch) = (output_file(dest), rio.timing(), rio.toucher());
    let beat = std::sync::Mutex::new(None::<LockBeat>);
    // The mux's last flush changes neither size nor mtime: its `"sync"` progress beats the file
    // it writes for a lock waiter (T10).
    let beats = |p: &Progress| {
        if p.pass == "sync"
            && let Some(path) = &path
        {
            let mut beat = beat.lock().unwrap_or_else(|e| e.into_inner());
            beat.get_or_insert_with(|| LockBeat::at(path.clone(), timing.lock_beat, touch))
                .progressed();
        }
    };
    let r = mux(&Tap {
        progress: Some(&beats),
        ..Tap::over(sink)
    });
    if let Some(b) = beat.into_inner().unwrap_or_else(|e| e.into_inner()) {
        b.stop(halt);
    }
    r
}

// §4.4: "on **every** increase of `bytes_done`, rate-limited to one call per 250 ms";
// "No synthetic heartbeats: every call means real forward progress".
pub(super) struct Activity {
    every: Duration,
    last_at: Option<Instant>,
    last: u64,
}

impl Activity {
    pub(super) fn new(every: Duration) -> Self {
        Self {
            every,
            last_at: None,
            last: 0,
        }
    }

    // Whether an increase to `done` is reported now; `last` always forces it.
    pub(super) fn due(&mut self, done: u64, last: bool) -> bool {
        let grew = done > self.last;
        let spaced = self.last_at.is_none_or(|t| t.elapsed() >= self.every);
        if grew && (spaced || last) {
            self.last = done;
            self.last_at = Some(Instant::now());
            return true;
        }
        false
    }
}

// T10 (§2.5): a waiter on `<target>.lock` sees the holder live only while the `.partial` changes
// size or mtime. Sync and verify change neither, so their progress bumps its mtime, at most once
// per `every` and on a thread of its own: a share may write back first, or hang.
pub(super) struct LockBeat {
    tick: Option<std::sync::mpsc::SyncSender<()>>,
    ended: std::sync::mpsc::Receiver<()>,
    every: Duration,
    last: Option<Instant>,
}

impl LockBeat {
    // No file, or no thread for it: no beats (best effort).
    pub(super) fn new(
        file: Option<std::fs::File>,
        every: Duration,
        touch: fn(&std::fs::File),
    ) -> Self {
        Self::spawn(file.map(|f| move || Some(f)), every, touch)
    }

    // `new` for a file not yet open: the beat's thread opens it, as a hung share must not
    // block the caller.
    fn at(path: PathBuf, every: Duration, touch: fn(&std::fs::File)) -> Self {
        let open = move || std::fs::OpenOptions::new().write(true).open(path).ok();
        Self::spawn(Some(open), every, touch)
    }

    fn spawn<F>(open: Option<F>, every: Duration, touch: fn(&std::fs::File)) -> Self
    where
        F: FnOnce() -> Option<std::fs::File> + Send + 'static,
    {
        let (tick, ticks) = std::sync::mpsc::sync_channel::<()>(1);
        let (over, ended) = std::sync::mpsc::channel::<()>();
        let started = open.and_then(|open| {
            let beats = move || {
                // Dropped in reverse: `ended` closes only once the file is closed.
                let _over = over;
                let Some(file) = open() else { return };
                while ticks.recv().is_ok() {
                    touch(&file);
                }
            };
            std::thread::Builder::new()
                .name("freemkv-remux-beat".into())
                .stack_size(crate::run::SMALL_STACK)
                .spawn(beats)
                .ok()
        });
        Self {
            tick: started.map(|_| tick),
            ended,
            every,
            last: None,
        }
    }

    // Never blocks: a beat still under way stands for this one.
    pub(super) fn progressed(&mut self) {
        if self.last.is_some_and(|t| t.elapsed() < self.every) {
            return;
        }
        if let Some(tick) = &self.tick {
            let _ = tick.try_send(());
        }
        self.last = Some(Instant::now());
    }

    // Ends it once its file is closed, so a rename finds no open handle; one that hangs is left
    // behind after 2 s or at a Stop.
    pub(super) fn stop(self, halt: &EngineHalt<'_>) {
        use std::sync::mpsc::RecvTimeoutError::Timeout;
        drop(self.tick);
        let start = Instant::now();
        while let Err(Timeout) = self.ended.recv_timeout(WAIT_SLICE) {
            if halt.is_cancelled() || start.elapsed() >= Duration::from_secs(2) {
                return;
            }
        }
    }
}
