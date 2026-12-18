use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// Passive OS-level directory watcher for iRacing `.ibt` files.
/// Uses 0% CPU while driving and emits a path only once file size stabilizes.
pub struct IbtFolderWatcher {
    _watcher: RecommendedWatcher,
    pub watch_dir: PathBuf,
    rx: Receiver<PathBuf>,
}

impl IbtFolderWatcher {
    /// `ctx` is woken when a finished recording is ready, so an idle window picks it up.
    pub fn start(dir: PathBuf, ctx: egui::Context) -> Result<Self, String> {
        let (raw_tx, raw_rx) = mpsc::channel::<PathBuf>();
        let (ready_tx, ready_rx) = mpsc::channel::<PathBuf>();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                match ev.kind {
                    EventKind::Create(_) | EventKind::Modify(_) => {
                        for path in ev.paths {
                            if path
                                .extension()
                                .and_then(|e| e.to_str())
                                .map(|e| e.eq_ignore_ascii_case("ibt"))
                                .unwrap_or(false)
                            {
                                let _ = raw_tx.send(path);
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
        .map_err(|e| format!("Failed to initialize OS file watcher: {}", e))?;

        watcher
            .watch(&dir, RecursiveMode::NonRecursive)
            .map_err(|e| format!("Failed to watch {}: {}", dir.display(), e))?;

        // Debounce thread: waits until an .ibt file stops growing for 1.5s (iRacing closed/flushed it)
        thread::Builder::new()
            .name("ibt-watcher-debounce".to_string())
            .spawn(move || {
                let mut pending: Option<(PathBuf, u64, Instant)> = None;
                loop {
                    // Nothing pending: sleep until the OS reports a change.
                    let next = if pending.is_some() {
                        raw_rx.recv_timeout(Duration::from_millis(400))
                    } else {
                        raw_rx
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                    };
                    match next {
                        Ok(path) => {
                            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                            pending = Some((path, size, Instant::now()));
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some((path, last_size, last_change)) = pending.take() {
                                let curr_size =
                                    std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                                if curr_size > 144 && curr_size == last_size {
                                    if last_change.elapsed() >= Duration::from_millis(1500) {
                                        let _ = ready_tx.send(path);
                                        ctx.request_repaint();
                                    } else {
                                        pending = Some((path, curr_size, last_change));
                                    }
                                } else if curr_size != last_size {
                                    pending = Some((path, curr_size, Instant::now()));
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| format!("Failed to spawn debounce thread: {}", e))?;

        Ok(Self {
            _watcher: watcher,
            watch_dir: dir,
            rx: ready_rx,
        })
    }

    pub fn try_recv_ready(&self) -> Option<PathBuf> {
        self.rx.try_recv().ok()
    }

    pub fn default_iracing_telemetry_dir() -> Option<PathBuf> {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)?;
        let candidate = home.join("Documents").join("iRacing").join("telemetry");
        if Path::new(&candidate).is_dir() {
            Some(candidate)
        } else {
            None
        }
    }
}
