//! Signs of life: progress rate limiting and the mtime beats a `<target>.lock` waiter watches.

use super::landing::remove_stale_partial;
use super::output_file;
use super::rio::{RemuxIo, create_new_file};
use crate::engine_halt::EngineHalt;
use crate::sink::{Event, Level, Sink};
use libfreemkv::halt::WAIT_SLICE;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// `mux`, given the sink the mux of `dest` reports to.
pub(super) fn with_mux_beat<R>(
    dest: &str,
    sink: &dyn Sink,
    halt: &EngineHalt<'_>,
    rio: &dyn RemuxIo,
    mux: impl FnOnce(&dyn Sink) -> R,
) -> R {
    let beat = MuxBeat {
        inner: sink,
        path: output_file(dest),
        every: rio.timing().lock_beat,
        touch: rio.toucher(),
        beat: Default::default(),
    };
    let r = mux(&beat);
    if let Some(b) = beat.beat.into_inner().unwrap_or_else(|e| e.into_inner()) {
        b.stop(halt);
    }
    r
}

// The mux's sink, whose `"sync"` progress also beats the file the mux writes.
struct MuxBeat<'a> {
    inner: &'a dyn Sink,
    path: Option<PathBuf>,
    every: Duration,
    touch: fn(&std::fs::File),
    beat: std::sync::Mutex<Option<LockBeat>>,
}

impl Sink for MuxBeat<'_> {
    fn log(&self, level: Level, msg: &str) {
        self.inner.log(level, msg)
    }
    fn title_opened(&self, title: &libfreemkv::DiscTitle) {
        self.inner.title_opened(title)
    }
    fn progress(&self, p: &crate::sink::Progress) {
        self.inner.progress(p);
        // The mux's last flush changes neither size nor mtime: its progress beats the file
        // for a lock waiter (T10).
        if p.pass == "sync"
            && let Some(path) = &self.path
        {
            let mut beat = self.beat.lock().unwrap_or_else(|e| e.into_inner());
            beat.get_or_insert_with(|| LockBeat::at(path.clone(), self.every, self.touch))
                .progressed();
        }
    }
    fn completed(&self, outcome: &crate::Outcome) {
        self.inner.completed(outcome)
    }
    fn event(&self, e: &Event<'_>) {
        self.inner.event(e)
    }
    fn should_cancel(&self) -> bool {
        self.inner.should_cancel()
    }
}

// A staged remux writes elsewhere, and a waiter on `<target>.lock` watches `<target>.partial`:
// that file stands in from the start, its mtime following the stage's. Detached: the share
// may hang.
pub(super) struct Beacon {
    stop: std::sync::mpsc::Sender<()>,
    ended: std::sync::mpsc::Receiver<()>,
}

impl Beacon {
    pub(super) fn start(stage: &Path, beacon: &Path, every: Duration) -> Option<Self> {
        remove_stale_partial(beacon)
            .and_then(|()| create_new_file(beacon).map(drop))
            .inspect_err(|e| {
                tracing::warn!(
                    target: "freemkv::engine",
                    "no progress file for a waiting remux: {e}"
                );
            })
            .ok()?;
        Self::follow(stage, beacon, every)
    }

    // The mtime of `to` follows every change of `from`.
    pub(super) fn follow(from: &Path, to: &Path, every: Duration) -> Option<Self> {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let (over, ended) = std::sync::mpsc::channel::<()>();
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        let follow = move || {
            use std::sync::mpsc::RecvTimeoutError::Timeout;
            let _over = over;
            let mut seen = None;
            while let Err(Timeout) = stopped.recv_timeout(every) {
                let stat = std::fs::metadata(&from).ok();
                let now = stat.map(|m| (m.len(), m.modified().ok()));
                if now.is_some() && now != seen {
                    seen = now;
                    let file = std::fs::OpenOptions::new().write(true).open(&to);
                    let _ = file.and_then(|f| f.set_modified(std::time::SystemTime::now()));
                }
            }
        };
        std::thread::Builder::new()
            .name("freemkv-remux-beacon".into())
            .stack_size(crate::run::SMALL_STACK)
            .spawn(follow)
            .ok()?;
        Some(Beacon { stop, ended })
    }

    // Ends it before the copy takes its file over; a hung beat is left behind.
    pub(super) fn stop(self) {
        drop(self.stop);
        let _ = self.ended.recv_timeout(Duration::from_secs(2));
    }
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
