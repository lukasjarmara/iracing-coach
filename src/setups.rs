//! Setups (`.sto`) downloaded in the browser go to iRacing's folder of the car.
//!
//! The car is not readable from the file: its contents are encrypted. While the coach is in a
//! car it is that car, otherwise the driver says which.

use crate::debrief::watcher::{documents_dir, NewDownloads};
use crate::engine::LiveCombo;
use crate::theme::{self, INK_COLOR, SUBTLE_COLOR};
use anyhow::{bail, Context, Result};
use eframe::egui::{self, RichText};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

const NO_FOLDER: &str = "Documents has no iRacing setups folder";

/// The finished files of `downloads`. Sleeps until a download folder changes.
fn watch(mut downloads: NewDownloads, ctx: egui::Context) -> Receiver<PathBuf> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("setup-downloads".into())
        .spawn(move || {
            let (changed, changes) = mpsc::channel();
            let watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
                // Looking into the folder is an event too.
                if event.is_ok_and(|e| !matches!(e.kind, EventKind::Access(_))) {
                    let _ = changed.send(());
                }
            });
            let Ok(mut watcher) = watcher else {
                return;
            };
            for dir in &downloads.dirs {
                if let Err(e) = watcher.watch(dir, RecursiveMode::NonRecursive) {
                    eprintln!("[setups] cannot watch the download folder: {e}");
                }
            }
            // The first look finds what came before the watcher was ready.
            loop {
                // The browser can hold the file a moment longer than it changes the folder.
                let mut quiet = 0;
                while quiet < 4 {
                    std::thread::sleep(Duration::from_millis(500));
                    quiet = if changes.try_iter().count() > 0 {
                        0
                    } else {
                        quiet + 1
                    };
                    while let Some(file) = downloads.take() {
                        if tx.send(file).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                }
                if changes.recv().is_err() {
                    return;
                }
            }
        });
    rx
}

/// Copies `file` to `folder`, the car's folder in iRacing's `setups`, and returns its name there.
/// A setup already there under that name stays.
fn install(setups: &Path, folder: &str, file: &Path) -> Result<String> {
    let name = file_name(file);
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    if !is_setup(&bytes) {
        bail!("{name} is not an iRacing setup");
    }
    if !setups.is_dir() {
        bail!(NO_FOLDER);
    }
    let dir = setups.join(folder);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let stem = file.file_stem().unwrap_or_default().to_string_lossy();
    let mut there = name.clone();
    let mut n = 2;
    loop {
        let dest = dir.join(&there);
        match OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut new) => {
                if let Err(e) = new.write_all(&bytes) {
                    drop(new);
                    let _ = std::fs::remove_file(&dest);
                    return Err(e).with_context(|| format!("writing {}", dest.display()));
                }
                return Ok(there);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if std::fs::read(&dest).is_ok_and(|old| old == bytes) {
                    return Ok(there);
                }
                there = format!("{stem} ({n}).sto");
                n += 1;
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", dest.display())),
        }
    }
}

/// Every setup starts with a 3 and the size of what follows.
fn is_setup(bytes: &[u8]) -> bool {
    let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    word(0) == Some(3) && word(4).is_some_and(|size| size > 0 && size as usize <= bytes.len() - 8)
}

/// The car folders in `setups`, those that look like the name of `file` first.
fn car_folders(setups: &Path, file: &Path) -> Vec<String> {
    let plain = |s: &str| -> Vec<char> {
        let letters = s.chars().filter(|c| c.is_alphanumeric());
        letters.flat_map(char::to_lowercase).collect()
    };
    let name = plain(&file.file_stem().unwrap_or_default().to_string_lossy());
    let mut folders: Vec<(usize, String)> = std::fs::read_dir(setups)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .map(|folder| {
            let shared = longest_shared(&name, &plain(&folder));
            // Shorter ones are chance.
            (if shared >= 4 { shared } else { 0 }, folder)
        })
        .collect();
    folders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    folders.into_iter().map(|(_, folder)| folder).collect()
}

/// Length of the longest run of characters in both.
fn longest_shared(a: &[char], b: &[char]) -> usize {
    let mut longest = 0;
    let mut ends = vec![0; b.len() + 1];
    for x in a {
        for (i, y) in b.iter().enumerate().rev() {
            ends[i + 1] = if x == y { ends[i] + 1 } else { 0 };
            longest = longest.max(ends[i + 1]);
        }
    }
    longest
}

fn file_name(file: &Path) -> String {
    file.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// A setup whose car the driver has to pick, and the folders to pick from.
struct Question {
    file: PathBuf,
    folders: Vec<String>,
}

/// The bar that says where a downloaded setup went, or asks which car it is for.
pub struct SetupBar {
    setups: Option<PathBuf>,
    downloads: Receiver<PathBuf>,
    questions: VecDeque<Question>,
    /// The car's name and the setups that went to it.
    added: Option<(String, Vec<String>)>,
    error: Option<String>,
}

impl SetupBar {
    pub fn start(ctx: egui::Context) -> Self {
        let setups = documents_dir().map(|d| d.join("iRacing").join("setups"));
        Self::new(setups, watch(NewDownloads::start("sto"), ctx))
    }

    fn new(setups: Option<PathBuf>, downloads: Receiver<PathBuf>) -> Self {
        Self {
            setups,
            downloads,
            questions: VecDeque::new(),
            added: None,
            error: None,
        }
    }

    /// Runs every frame, minimized too. `live` is the car the coach is in.
    pub fn poll(&mut self, ctx: &egui::Context, live: Option<&LiveCombo>) {
        while let Ok(file) = self.downloads.try_recv() {
            // One folder name, not a path out of `setups`.
            let car = live
                .filter(|l| Path::new(&l.car_folder).file_name() == Some(l.car_folder.as_ref()));
            if let Some(live) = car {
                self.add(&file, &live.car_folder, &live.car);
                continue;
            }
            let folders = self.setups.iter().flat_map(|s| car_folders(s, &file));
            let folders: Vec<String> = folders.collect();
            if folders.is_empty() {
                self.error = Some(format!("Setup not added: {NO_FOLDER}"));
            } else {
                self.questions.push_back(Question { file, folders });
            }
            // The browser is in front of the app.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn add(&mut self, file: &Path, folder: &str, car: &str) {
        let setups = self.setups.as_deref().unwrap_or(Path::new(""));
        let name = match install(setups, folder, file) {
            Ok(name) => name,
            Err(e) => {
                self.error = Some(format!("Setup not added: {e:#}"));
                return;
            }
        };
        match &mut self.added {
            Some((to, names)) if to == car => {
                names.retain(|n| *n != name);
                names.push(name);
            }
            _ => self.added = Some((car.to_string(), vec![name])),
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) {
        if self.questions.is_empty() && self.added.is_none() && self.error.is_none() {
            return;
        }
        egui::TopBottomPanel::top("setup_bar")
            .frame(
                egui::Frame::new()
                    .fill(SUBTLE_COLOR)
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.set_height(28.0);
                    let text = self.row(ui);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(text).truncate());
                    });
                });
            });
    }

    /// The buttons of the bar. Returns its text.
    fn row(&mut self, ui: &mut egui::Ui) -> RichText {
        if let Some(e) = self.error.clone() {
            if ui.button("Close").clicked() {
                self.error = None;
            }
            return RichText::new(e).color(theme::BRAKE_RED);
        }
        if let Some(q) = self.questions.front() {
            let text = format!("Which car is {} for?", file_name(&q.file));
            let mut picked = None;
            let skip = ui.button("Don't add it").clicked();
            ui.menu_button("Pick the car ⏷", |ui| {
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        for folder in &q.folders {
                            if ui.button(folder).clicked() {
                                picked = Some(folder.clone());
                                ui.close_menu();
                            }
                        }
                    });
            });
            if skip || picked.is_some() {
                let file = self.questions.pop_front().map(|q| q.file);
                if let (Some(file), Some(folder)) = (file, picked) {
                    self.add(&file, &folder, &folder);
                }
            }
            return RichText::new(text).color(INK_COLOR);
        }
        let Some((car, names)) = &self.added else {
            return RichText::default();
        };
        let (what, it) = match names.as_slice() {
            [one] => (one.clone(), "it"),
            more => (format!("{} setups", more.len()), "them"),
        };
        let text =
            format!("{what} added for {car}. Load {it} in iRacing under Garage > My Setups.");
        if ui.button("OK").clicked() {
            self.added = None;
        }
        RichText::new(text).color(INK_COLOR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(text: &str) -> Vec<u8> {
        let mut bytes = vec![3, 0, 0, 0, text.len() as u8, 0, 0, 0];
        bytes.extend(text.as_bytes());
        bytes
    }

    #[test]
    fn a_new_setup_in_the_download_folder_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.sto"), setup("old")).unwrap();
        let downloads = NewDownloads::in_dirs(vec![dir.path().into()], "sto");
        let rx = watch(downloads, egui::Context::default());
        let part = dir.path().join("new.sto.crdownload");
        let file = dir.path().join("new.sto");
        std::fs::write(&part, setup("new")).unwrap();
        std::fs::rename(&part, &file).unwrap();
        let found = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(found.file_name(), file.file_name());
        assert!(rx.recv_timeout(Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_download_goes_to_the_car_the_coach_is_in_or_waits_for_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let setups = dir.path().join("setups");
        std::fs::create_dir_all(setups.join("audir8lmsevo2gt3")).unwrap();
        std::fs::create_dir_all(setups.join("ferrari296gt3")).unwrap();
        let file = dir.path().join("26S1_Ferrari296_Spa_R.sto");
        let there = setups
            .join("ferrari296gt3")
            .join("26S1_Ferrari296_Spa_R.sto");
        let (tx, rx) = mpsc::channel();
        let mut bar = SetupBar::new(Some(setups.clone()), rx);
        let ctx = egui::Context::default();
        let mut live = LiveCombo {
            car_id: 1,
            track_id: 2,
            car: "Ferrari 296 GT3".into(),
            car_folder: "ferrari296gt3".into(),
            track: String::new(),
            track_length_m: None,
            beeps_from: None,
            lap_s: None,
        };
        let download = |bar: &mut SetupBar, bytes: &[u8], live: Option<&LiveCombo>| {
            std::fs::write(&file, bytes).unwrap();
            tx.send(file.clone()).unwrap();
            bar.poll(&ctx, live);
        };

        download(&mut bar, &setup("one"), Some(&live));
        assert_eq!(std::fs::read(&there).unwrap(), setup("one"));
        // The same one again, then another under the same name.
        download(&mut bar, &setup("one"), Some(&live));
        download(&mut bar, &setup("two"), Some(&live));
        assert_eq!(std::fs::read(&there).unwrap(), setup("one"));
        let second = "26S1_Ferrari296_Spa_R (2).sto";
        let bytes = std::fs::read(there.with_file_name(second)).unwrap();
        assert_eq!(bytes, setup("two"));
        assert_eq!(bar.added.as_ref().unwrap().1.last().unwrap(), second);
        assert_eq!(
            std::fs::read_dir(there.parent().unwrap()).unwrap().count(),
            2
        );
        assert!(bar.error.is_none() && bar.questions.is_empty());

        download(&mut bar, b"<html>Sign in</html>", Some(&live));
        // A good one after it does not hide the error.
        download(&mut bar, &setup("one"), Some(&live));
        assert!(bar.error.take().unwrap().contains("not an iRacing setup"));

        download(&mut bar, &setup("three"), None);
        live.car_folder = "../elsewhere".into();
        download(&mut bar, &setup("three"), Some(&live));
        assert_eq!(bar.questions.len(), 2);
        assert_eq!(
            bar.questions[0].folders,
            ["ferrari296gt3", "audir8lmsevo2gt3"]
        );
    }
}
