use std::collections::HashSet;
use std::path::PathBuf;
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
            .watch(&dir, RecursiveMode::Recursive)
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
                                        if is_open_for_write(&path) {
                                            pending = Some((path, curr_size, Instant::now()));
                                        } else {
                                            let _ = ready_tx.send(path);
                                            ctx.request_repaint();
                                        }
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

    /// The latest finished recording; several can wait while the window is minimized.
    pub fn try_recv_ready(&self) -> Option<PathBuf> {
        self.rx.try_iter().last()
    }

    pub fn default_iracing_telemetry_dir() -> Option<PathBuf> {
        let iracing = documents_dir()?.join("iRacing");
        // iRacing creates `telemetry` with the first recording.
        [iracing.join("telemetry"), iracing]
            .into_iter()
            .find(|dir| dir.is_dir())
    }
}

/// True while iRacing (or another writer) still holds the `.ibt` open for writing.
#[cfg(windows)]
fn is_open_for_write(path: &std::path::Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    // Allow concurrent readers (Garage 61 uploader, antivirus) and deletes,
    // but refuse with ERROR_SHARING_VIOLATION if any writer still holds the file.
    const FILE_SHARE_READ: u32 = 1;
    const FILE_SHARE_DELETE: u32 = 4;
    matches!(
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
    )
}

#[cfg(not(windows))]
fn is_open_for_write(_path: &std::path::Path) -> bool {
    false
}

/// CSV files that appear in Downloads after `start`.
pub struct NewDownloads {
    dir: PathBuf,
    seen: HashSet<PathBuf>,
}

impl NewDownloads {
    pub fn start() -> Option<Self> {
        Some(Self::in_dir(downloads_dir()?))
    }

    fn in_dir(dir: PathBuf) -> Self {
        let seen = csv_files(&dir).collect();
        Self { dir, seen }
    }

    /// A finished download, once. A browser can hold its place with an empty file.
    pub fn take(&mut self) -> Option<PathBuf> {
        let new = csv_files(&self.dir).find(|p| {
            !self.seen.contains(p)
                && std::fs::metadata(p).is_ok_and(|m| m.len() > 0)
                && !is_open_for_write(p)
        })?;
        self.seen.insert(new.clone());
        Some(new)
    }
}

fn csv_files(dir: &std::path::Path) -> impl Iterator<Item = PathBuf> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    files
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv")))
}

#[cfg(windows)]
fn documents_dir() -> Option<PathBuf> {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Documents)
}

#[cfg(windows)]
fn downloads_dir() -> Option<PathBuf> {
    known_folder(&windows_sys::Win32::UI::Shell::FOLDERID_Downloads)
}

/// Windows knows where a folder is; OneDrive often moves Documents out of the user's folder.
#[cfg(windows)]
fn known_folder(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut path = std::ptr::null_mut();
    // SAFETY: on success `path` is a NUL-terminated string. It is freed either way, as documented.
    unsafe {
        let result = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut path);
        let dir = (result == 0).then(|| {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            std::ffi::OsString::from_wide(std::slice::from_raw_parts(path, len)).into()
        });
        CoTaskMemFree(path.cast());
        dir
    }
}

#[cfg(not(windows))]
fn documents_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Documents"))
}

#[cfg(not(windows))]
fn downloads_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Downloads"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_each_new_csv_once_when_it_is_complete() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        std::fs::write(file("old.csv"), "x").unwrap();
        let mut downloads = NewDownloads::in_dir(dir.path().to_path_buf());
        std::fs::write(file("lap.csv"), "").unwrap();
        std::fs::write(file("lap.csv.part"), "x").unwrap();
        assert_eq!(downloads.take(), None);
        std::fs::rename(file("lap.csv.part"), file("lap.csv")).unwrap();
        assert_eq!(downloads.take(), Some(file("lap.csv")));
        assert_eq!(downloads.take(), None);
    }

    #[test]
    fn finds_a_recording_in_a_folder_created_later() {
        let dir = tempfile::tempdir().unwrap();
        let watcher =
            IbtFolderWatcher::start(dir.path().to_path_buf(), egui::Context::default()).unwrap();
        let telemetry = dir.path().join("telemetry");
        std::fs::create_dir(&telemetry).unwrap();
        // Linux adds its watch on the new folder a moment later; Windows watches the whole tree.
        thread::sleep(Duration::from_millis(300));
        let path = telemetry.join("stint.ibt");
        std::fs::write(&path, [0u8; 200]).unwrap();
        let found = watcher.rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(found.file_name(), path.file_name());
    }

    #[cfg(windows)]
    #[test]
    fn windows_tells_where_documents_is() {
        assert!(documents_dir().unwrap().is_absolute());
    }

    #[cfg(windows)]
    #[test]
    fn open_writer_defers_recording_but_reader_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stint.ibt");
        let writer = std::fs::File::create(&path).unwrap();
        assert!(is_open_for_write(&path));
        drop(writer);
        assert!(!is_open_for_write(&path));
        let _reader = std::fs::File::open(&path).unwrap();
        assert!(!is_open_for_write(&path));
    }
}
