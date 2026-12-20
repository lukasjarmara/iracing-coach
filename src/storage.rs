//! Where the app keeps its files: `Documents\iRacing Coach`.

use crate::config::Config;
use crate::debrief::watcher::documents_dir;
use anyhow::Result;
use std::path::{Path, PathBuf};

const CONFIG: &str = "config.json";
const CACHE: &str = "cache";

/// The settings file; the cache and the coach's log are beside it. Versions before 0.19.2
/// kept all of it beside the exe: the first start moves it.
pub fn config_path(exe: &Path) -> PathBuf {
    let beside_exe = exe.parent().unwrap_or(Path::new("."));
    match documents_dir() {
        Some(documents) => config_in(&documents.join("iRacing Coach"), beside_exe),
        None => beside_exe.join(CONFIG),
    }
}

fn config_in(dir: &Path, old: &Path) -> PathBuf {
    let config = dir.join(CONFIG);
    if config.exists() {
        return config;
    }
    match move_files(old, dir) {
        Ok(()) => config,
        // Windows can refuse apps it does not know in Documents.
        Err(e) => {
            eprintln!("[config] keeping files in {}: {e:#}", old.display());
            old.join(CONFIG)
        }
    }
}

/// Deletes nothing until everything is copied. The settings go last: once they are in
/// `new`, they are used from there.
fn move_files(old: &Path, new: &Path) -> Result<()> {
    std::fs::create_dir_all(new)?;
    tempfile::NamedTempFile::new_in(new)?;
    if old.canonicalize()? == new.canonicalize()? {
        return Ok(());
    }

    let mut settings = Config::read_fields(&old.join(CONFIG))?;
    // Another program's file can have the same name. Saved settings have all of these.
    let ours = [
        "garage61_token",
        "nvidia_nim_api_key",
        "reference_csv",
        "brake_offset_m",
    ];
    settings = settings.filter(|s| ours.iter().any(|&key| s.contains_key(key)));

    let mut moved = Vec::new();
    let cache_dir = settings.as_ref().and_then(|s| s.get("cache_dir")?.as_str());
    match cache_dir {
        Some(dir) if dir != CACHE => {
            let dir = old.join(dir).to_string_lossy().into_owned();
            if let Some(settings) = &mut settings {
                settings.insert("cache_dir".into(), dir.into());
            }
        }
        _ => copy_cache(&old.join(CACHE), &new.join(CACHE), &mut moved)?,
    }
    if let Some(settings) = &settings {
        Config::write_file(settings, &new.join(CONFIG), false)?;
        moved.extend([CONFIG, "coach.lock"].map(|name| old.join(name)));
        if std::fs::copy(old.join("coach.log"), new.join("coach.log")).is_ok() {
            moved.push(old.join("coach.log"));
        }
    }

    for file in moved {
        let _ = std::fs::remove_file(file);
    }
    // Only empty folders go.
    let compared = old.join(CACHE).join("compared");
    for combo in std::fs::read_dir(&compared).into_iter().flatten().flatten() {
        let _ = std::fs::remove_dir(combo.path());
    }
    let _ = std::fs::remove_dir(compared);
    let _ = std::fs::remove_dir(old.join(CACHE));
    Ok(())
}

/// Copies what the app made; a folder named `cache` can hold files of others too.
fn copy_cache(from: &Path, to: &Path, copied: &mut Vec<PathBuf>) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default();
        let target = to.join(name);
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name == "compared" || name.starts_with("car_") {
                copy_cache(&path, &target, copied)?;
            }
            continue;
        }
        let ours = ["own_car_", "turns_car_", "chosen_car_", "iracing_car_"];
        let in_compared = from.file_name().is_some_and(|dir| dir != CACHE);
        if in_compared || ours.iter().any(|prefix| name.starts_with(prefix)) {
            std::fs::create_dir_all(to)?;
            std::fs::copy(&path, &target)?;
            copied.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn moves_the_files_of_older_versions_once() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("Downloads"), dir.path().join("Coach"));
        let compared = "cache/compared/car_1__track_2/lap.csv";
        write(old.join(CONFIG), r#"{"garage61_token":"t","later":1}"#);
        write(old.join("cache/own_car_1__track_2.csv"), "lap");
        write(old.join(compared), "rival");
        write(old.join("cache/photo.jpg"), "theirs");

        assert_eq!(config_in(&new, &old), new.join(CONFIG));
        let text = std::fs::read_to_string(new.join(CONFIG)).unwrap();
        assert!(text.contains("\"later\": 1"));
        assert!(new.join("cache/own_car_1__track_2.csv").exists());
        assert!(new.join(compared).exists());
        let left = Vec::from_iter(std::fs::read_dir(&old).unwrap().flatten());
        assert_eq!(left.len(), 1);
        assert!(old.join("cache/photo.jpg").exists());
        assert!(!old.join("cache/compared").exists());

        write(old.join(CONFIG), r#"{"garage61_token":"older"}"#);
        config_in(&new, &old);
        let config = Config::load_file(&new.join(CONFIG)).unwrap().unwrap();
        assert_eq!(config.garage61_token, "t");
    }

    #[test]
    fn stays_beside_the_exe_when_documents_is_closed_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("Downloads");
        write(old.join(CONFIG), r#"{"garage61_token":"t"}"#);
        write(dir.path().join("Coach"), "a file where the folder would go");
        let config = config_in(&dir.path().join("Coach"), &old);
        assert_eq!(config, old.join(CONFIG));
        assert!(config.exists());
    }

    #[test]
    fn leaves_the_settings_of_another_program() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("Downloads"), dir.path().join("Coach"));
        write(old.join(CONFIG), r#"{"theme":"dark","overlay":{}}"#);
        assert!(!config_in(&new, &old).exists());
        assert!(old.join(CONFIG).exists());
    }
}
