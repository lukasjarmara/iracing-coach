use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::debrief::ibt::parser::track_and_car;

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

/// A recording in the telemetry folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub path: PathBuf,
    pub track: String,
    pub car: String,
    pub at: SystemTime,
}

/// The newest `count` recordings with a full lap under `dir`, the latest first.
pub fn recent_recordings(dir: &Path, count: usize) -> Vec<Recording> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.metadata() {
                Ok(m) if m.is_dir() => dirs.push(path),
                Ok(m)
                    if path
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("ibt")) =>
                {
                    files.extend(m.modified().map(|at| (at, path)));
                }
                _ => {}
            }
        }
    }
    files.sort_by(|a, b| b.cmp(a));
    let read = |(at, path): (SystemTime, PathBuf)| {
        let (track, car) = track_and_car(&path)?;
        Some(Recording {
            path,
            track,
            car,
            at,
        })
    };
    files.into_iter().filter_map(read).take(count).collect()
}

/// True while iRacing (or another writer) still holds the `.ibt` open for writing.
#[cfg(windows)]
fn is_open_for_write(path: &Path) -> bool {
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
fn is_open_for_write(_path: &Path) -> bool {
    false
}

/// Files of one type that browsers download after `start`.
pub struct NewDownloads {
    pub dirs: Vec<PathBuf>,
    extension: &'static str,
    seen: HashSet<PathBuf>,
}

impl NewDownloads {
    pub fn start(extension: &'static str) -> Self {
        let downloads = downloads_dir().unwrap_or_default();
        let app_data = |name| std::env::var_os(name).map(PathBuf::from);
        let dirs = match (
            default_browser(),
            app_data("LOCALAPPDATA"),
            app_data("APPDATA"),
        ) {
            (Some(browser), Some(local), Some(roaming)) => {
                browser_download_dirs(&browser, &local, &roaming, &downloads)
            }
            _ => vec![downloads],
        };
        Self::in_dirs(dirs, extension)
    }

    pub(crate) fn in_dirs(mut dirs: Vec<PathBuf>, extension: &'static str) -> Self {
        // One folder under two spellings would give its files twice.
        let mut known = HashSet::new();
        dirs.retain(|d| d.canonicalize().is_ok_and(|d| known.insert(d)));
        let seen = files(&dirs, extension).collect();
        Self {
            dirs,
            extension,
            seen,
        }
    }

    /// A finished download, once. A browser can hold its place with an empty file.
    pub fn take(&mut self) -> Option<PathBuf> {
        // Once deleted, the same name is a new download.
        self.seen.retain(|p| p.exists());
        let new = files(&self.dirs, self.extension).find(|p| {
            !self.seen.contains(p)
                && std::fs::metadata(p).is_ok_and(|m| m.len() > 0)
                && !is_open_for_write(p)
        })?;
        self.seen.insert(new.clone());
        Some(new)
    }
}

/// Where the browser Windows calls `prog_id` saves downloads, for each of its profiles:
/// the folder set in it, or the `downloads` of Windows.
fn browser_download_dirs(
    prog_id: &str,
    local: &Path,
    roaming: &Path,
    downloads: &Path,
) -> Vec<PathBuf> {
    let chromium = [
        ("ChromeHTML", "Google/Chrome"),
        ("MSEdgeHTM", "Microsoft/Edge"),
        ("BraveHTML", "BraveSoftware/Brave-Browser"),
    ];
    let mut dirs = Vec::new();
    if let Some((_, folder)) = chromium.iter().find(|(id, _)| prog_id.starts_with(id)) {
        dirs = chromium_dirs(&local.join(folder).join("User Data"), downloads);
    } else if prog_id.starts_with("Firefox") {
        dirs = firefox_dirs(&roaming.join("Mozilla/Firefox/Profiles"), downloads);
    }
    if dirs.is_empty() {
        dirs.push(downloads.to_path_buf());
    }
    dirs
}

fn chromium_dirs(user_data: &Path, downloads: &Path) -> Vec<PathBuf> {
    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct Preferences {
        download: Download,
        savefile: Download,
    }
    #[derive(Default, serde::Deserialize)]
    #[serde(default)]
    struct Download {
        default_directory: Option<PathBuf>,
        prompt_for_download: bool,
    }
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let state: serde_json::Value =
        serde_json::from_str(&read(user_data.join("Local State"))).unwrap_or_default();
    let profiles = state["profile"]["info_cache"].as_object();

    let mut dirs = Vec::new();
    for profile in profiles.into_iter().flat_map(|p| p.keys()) {
        let text = read(user_data.join(profile).join("Preferences"));
        let p: Preferences = serde_json::from_str(&text).unwrap_or_default();
        // Asked where to save, people mostly keep the last folder.
        let last = p.savefile.default_directory;
        dirs.extend(last.filter(|_| p.download.prompt_for_download));
        let set = p.download.default_directory;
        dirs.push(set.unwrap_or_else(|| downloads.to_path_buf()));
    }
    dirs
}

fn firefox_dirs(profiles: &Path, downloads: &Path) -> Vec<PathBuf> {
    let profiles = std::fs::read_dir(profiles).into_iter().flatten().flatten();
    let prefs = profiles.filter_map(|p| std::fs::read_to_string(p.path().join("prefs.js")).ok());
    prefs
        .map(|text| {
            let set = text.lines().find_map(|line| {
                let dir = line.strip_prefix(r#"user_pref("browser.download.dir", "#)?;
                serde_json::from_str(dir.strip_suffix(");")?).ok()
            });
            set.unwrap_or_else(|| downloads.to_path_buf())
        })
        .collect()
}

/// The name Windows has for the browser that opens links, such as `ChromeHTML`.
#[cfg(windows)]
fn default_browser() -> Option<String> {
    use windows_sys::Win32::UI::Shell::{AssocQueryStringW, ASSOCF_IS_PROTOCOL, ASSOCSTR_PROGID};
    let https: Vec<u16> = "https\0".encode_utf16().collect();
    let mut name = [0u16; 256];
    let mut len = name.len() as u32;
    // SAFETY: `https` is NUL-terminated and `len` is the size of `name`.
    let result = unsafe {
        AssocQueryStringW(
            ASSOCF_IS_PROTOCOL,
            ASSOCSTR_PROGID,
            https.as_ptr(),
            std::ptr::null(),
            name.as_mut_ptr(),
            &mut len,
        )
    };
    let end = name.iter().position(|&c| c == 0)?;
    (result == 0).then(|| String::from_utf16_lossy(&name[..end]))
}

#[cfg(not(windows))]
fn default_browser() -> Option<String> {
    None
}

fn files<'a>(dirs: &'a [PathBuf], extension: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    let entries = dirs.iter().flat_map(std::fs::read_dir).flatten().flatten();
    entries.map(|e| e.path()).filter(move |p| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(extension))
    })
}

#[cfg(windows)]
pub(crate) fn documents_dir() -> Option<PathBuf> {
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
pub(crate) fn documents_dir() -> Option<PathBuf> {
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
        let twice = vec![dir.path().to_path_buf(), dir.path().join(".")];
        let mut downloads = NewDownloads::in_dirs(twice, "csv");
        std::fs::write(file("lap.csv"), "").unwrap();
        std::fs::write(file("lap.csv.part"), "x").unwrap();
        assert_eq!(downloads.take(), None);
        std::fs::rename(file("lap.csv.part"), file("lap.csv")).unwrap();
        assert_eq!(downloads.take(), Some(file("lap.csv")));
        assert_eq!(downloads.take(), None);
        std::fs::remove_file(file("lap.csv")).unwrap();
        assert_eq!(downloads.take(), None);
        std::fs::write(file("lap.csv"), "y").unwrap();
        assert_eq!(downloads.take(), Some(file("lap.csv")));
    }

    #[test]
    fn reads_where_the_default_browser_saves_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let file = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let chrome =
            |path: &str, text: &str| file(&format!("Google/Chrome/User Data/{path}"), text);
        chrome("System Profile/Preferences", "{}");
        chrome(
            "Local State",
            r#"{"profile":{"info_cache":{"Default":{},"Profile 3":{}}}}"#,
        );
        chrome(
            "Default/Preferences",
            r#"{"download":{"default_directory":"F:\\Downloads"},
                "savefile":{"default_directory":"D:\\Pictures"}}"#,
        );
        chrome("Profile 3/Preferences", "{}");
        file(
            "Mozilla/Firefox/Profiles/x.default/prefs.js",
            "user_pref(\"browser.download.dir\", \"G:\\\\Laps\");\r\n",
        );
        let dirs = |browser| {
            browser_download_dirs(browser, dir.path(), dir.path(), Path::new("Downloads"))
        };
        assert_eq!(
            dirs("ChromeHTML"),
            [r"F:\Downloads", "Downloads"].map(PathBuf::from)
        );
        assert_eq!(dirs("FirefoxURL-308046B0AF4A39CB"), [Path::new(r"G:\Laps")]);
        assert_eq!(dirs("MSEdgeHTM"), [Path::new("Downloads")]);
        assert_eq!(dirs("OperaStable"), [Path::new("Downloads")]);
    }

    #[test]
    fn lists_the_latest_recordings_that_have_a_full_lap() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, laps: i32, age_h: u64| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut bytes = crate::debrief::ibt::sample::generate_sample_ibt_bytes(2);
            bytes[136..140].copy_from_slice(&laps.to_le_bytes());
            std::fs::write(&path, bytes).unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            let at = SystemTime::now() - Duration::from_secs(age_h * 3600);
            file.set_modified(at).unwrap();
            path
        };
        let old = write("old.ibt", 9, 50);
        let new = write("race/new.IBT", 2, 1);
        write("oldest.ibt", 9, 90);
        write("out_lap.ibt", 1, 0);
        std::fs::write(dir.path().join("broken.ibt"), "x").unwrap();
        std::fs::write(dir.path().join("lap.csv"), "x").unwrap();

        let found = recent_recordings(dir.path(), 2);
        assert_eq!(
            found.iter().map(|r| &r.path).collect::<Vec<_>>(),
            [&new, &old]
        );
        assert!(!found[0].track.is_empty() && !found[0].car.is_empty());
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
