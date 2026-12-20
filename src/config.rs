//! JSON configuration (`config.json`), every field optional.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Repaint rate of the overlay (telemetry/beeps always run at 60 Hz regardless).
    pub fps: u32,
    /// Seconds of driving history shown in the rolling trace.
    pub trace_seconds: f32,
    /// Whole-window opacity on Windows (`SetLayeredWindowAttributes`), clamped 120..=255.
    pub background_alpha: u8,
    /// Draw the reference lap and the countdown beats over the live trace.
    pub show_reference: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        OverlayConfig {
            x: 40.0,
            y: 40.0,
            width: 480.0,
            height: 220.0,
            fps: 60,
            trace_seconds: 7.0,
            background_alpha: 215,
            show_reference: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub garage61_token: String,
    pub nvidia_nim_api_key: String,
    pub nvidia_nim_model: String,
    /// Cue this many meters before the reference brake point (learning margin).
    pub brake_offset_m: f32,
    /// Brake pressure (%) that starts a braking zone.
    pub min_brake_pct: f32,
    /// Brake events closer than this (LapDistPct) are merged (trail-brake taps).
    pub min_gap_pct: f64,
    /// Beep for light brake brushes (peak brake < 30%).
    pub include_light_zones: bool,
    /// Beep a gentle 2-beat LIFT cue for corners the reference takes with only a lift.
    pub include_lift_zones: bool,
    /// Sustained |lateral G| that makes a corner (Turn N detection).
    pub corner_min_lat_g: f32,
    pub enable_beeps: bool,
    /// Speak radio calls with Windows text-to-speech.
    pub enable_voice_coach: bool,
    /// Pick the N-th fastest Garage 61 lap as reference (avoids freak tow/esports outliers).
    pub g61_target_rank: usize,
    /// Maximum lap age passed to Garage 61 `GET /laps?age=...`:
    /// `-1` = current iRacing season (default), `-2` = last 2 seasons, positive `N` = last `N` days, `null` = all time.
    pub g61_max_age: Option<i64>,
    /// Optional local Garage 61 CSV used instead of downloading.
    pub reference_csv: Option<String>,
    pub cache_dir: String,
    /// The last lap opened in the debrief was picked from Garage 61, not from a file.
    pub open_from_garage61: bool,
    pub sample_hz: f64,
    pub overlay: OverlayConfig,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            garage61_token: String::new(),
            nvidia_nim_api_key: String::new(),
            nvidia_nim_model: crate::nim::DEFAULT_MODEL.to_string(),
            brake_offset_m: 4.0,
            min_brake_pct: 12.0,
            min_gap_pct: 0.035,
            include_light_zones: true,
            include_lift_zones: true,
            corner_min_lat_g: crate::telemetry::DEFAULT_CORNER_MIN_LAT_G,
            enable_beeps: true,
            enable_voice_coach: true,
            g61_target_rank: 5,
            g61_max_age: Some(-1),
            reference_csv: None,
            cache_dir: "cache".to_string(),
            open_from_garage61: false,
            sample_hz: crate::telemetry::DEFAULT_HZ,
            overlay: OverlayConfig::default(),
        }
    }
}

impl Config {
    /// Load `path` if it exists (defaults otherwise), then apply environment overrides
    /// `GARAGE61_TOKEN` and `NVIDIA_NIM_API_KEY` / `NIM_API_KEY`.
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg = Self::load_file(path)?.unwrap_or_default();
        cfg.apply_env();
        Ok(cfg)
    }

    pub fn load_file(path: &Path) -> Result<Option<Self>> {
        Self::read_file(path)?
            .map(|text| Self::from_json(&text))
            .transpose()
            .with_context(|| format!("parsing {}", path.display()))
    }

    /// The file as it is, with keys this version does not know.
    pub(crate) fn read_fields(path: &Path) -> Result<Option<Map<String, Value>>> {
        Self::read_file(path)?
            .map(|text| serde_json::from_str(without_bom(&text)))
            .transpose()
            .with_context(|| format!("parsing {}", path.display()))
    }

    /// `cache_dir`, which is relative to the folder of the settings file at `config`.
    pub fn cache_dir_from(&self, config: &Path) -> PathBuf {
        config
            .parent()
            .unwrap_or(Path::new(""))
            .join(&self.cache_dir)
    }

    fn read_file(path: &Path) -> Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn from_json(text: &str) -> Result<Self> {
        let mut cfg: Config = serde_json::from_str(without_bom(text))?;
        cfg.sanitize();
        Ok(cfg)
    }

    fn apply_env(&mut self) {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        if let Some(v) = env("GARAGE61_TOKEN") {
            self.garage61_token = v;
        }
        if let Some(v) = env("NVIDIA_NIM_API_KEY").or_else(|| env("NIM_API_KEY")) {
            self.nvidia_nim_api_key = v;
        }
    }

    fn sanitize(&mut self) {
        if !(self.sample_hz > 1.0 && self.sample_hz <= 1000.0) {
            self.sample_hz = crate::telemetry::DEFAULT_HZ;
        }
        if !self.brake_offset_m.is_finite() {
            self.brake_offset_m = 0.0;
        }
        self.min_brake_pct = self.min_brake_pct.clamp(1.0, 100.0);
        self.min_gap_pct = self.min_gap_pct.clamp(0.0, 0.5);
        self.g61_target_rank = self.g61_target_rank.max(1);
        if !self.corner_min_lat_g.is_finite() {
            self.corner_min_lat_g = crate::telemetry::DEFAULT_CORNER_MIN_LAT_G;
        }
        self.corner_min_lat_g = self.corner_min_lat_g.clamp(0.2, 3.0);
        self.overlay.background_alpha = self.overlay.background_alpha.max(120);
        self.overlay.fps = self.overlay.fps.clamp(5, 144);
        self.overlay.width = self.overlay.width.max(200.0);
        self.overlay.height = self.overlay.height.max(100.0);
        self.overlay.trace_seconds = self.overlay.trace_seconds.clamp(2.0, 30.0);
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        Self::write_file(self, path, true)
    }

    pub fn save_new(&self, path: &Path) -> Result<()> {
        Self::write_file(self, path, false)
    }

    pub(crate) fn write_file(value: &impl Serialize, path: &Path, replace: bool) -> Result<()> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut temporary = tempfile::NamedTempFile::new_in(directory)
            .with_context(|| format!("creating temporary config in {}", directory.display()))?;
        serde_json::to_writer_pretty(&mut temporary, value)?;
        temporary.write_all(b"\n")?;
        let result = if replace {
            temporary.persist(path)
        } else {
            temporary.persist_noclobber(path)
        };
        result
            .map(|_| ())
            .map_err(|error| error.error)
            .with_context(|| format!("saving {}", path.display()))
    }

    /// Edit just the selected JSON keys so older builds preserve newer settings.
    pub fn edit_file(
        path: &Path,
        create_if_missing: bool,
        edit: impl FnOnce(&mut Map<String, Value>) -> Result<()>,
    ) -> Result<()> {
        let existing = Self::read_file(path)?;
        let mut value = match existing.as_deref() {
            Some(text) => {
                Self::from_json(text).with_context(|| format!("parsing {}", path.display()))?;
                serde_json::from_str(without_bom(text))?
            }
            None if create_if_missing => serde_json::to_value(Self::default())?,
            None => bail!("{} disappeared. Reopen setup to create it.", path.display()),
        };
        let fields = value
            .as_object_mut()
            .context("config must be a JSON object")?;
        edit(fields)?;
        Self::write_file(&value, path, existing.is_some())
    }

    /// Persist only the overlay geometry, re-reading the file first so secrets coming
    /// from environment variables are never written to disk.
    pub fn save_overlay_geometry(
        path: &Path,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> Result<()> {
        Self::edit_file(path, true, |fields| {
            let overlay = fields
                .entry("overlay")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .context("overlay config must be a JSON object")?;
            overlay.insert("x".into(), json!(x));
            overlay.insert("y".into(), json!(y));
            overlay.insert("width".into(), json!(width.max(200.0)));
            overlay.insert("height".into(), json!(height.max(100.0)));
            Ok(())
        })
    }
}

fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let cfg = Config::from_json(include_str!("../config.example.json")).unwrap();
        assert_eq!(cfg.nvidia_nim_model, "meta/llama-3.3-70b-instruct");
        assert_eq!(cfg.brake_offset_m, 4.0);
        assert_eq!(cfg.g61_target_rank, 5);
        assert_eq!(cfg.overlay.trace_seconds, 7.0);
        assert_eq!(cfg.overlay.background_alpha, 215);
        assert!(cfg.include_lift_zones);
        assert_eq!(cfg.corner_min_lat_g, 0.55);
    }

    #[test]
    fn config_saved_as_utf8_with_bom_loads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(&path, "\u{feff}{\"brake_offset_m\": 12}").unwrap();
        assert_eq!(
            Config::load_file(&path).unwrap().unwrap().brake_offset_m,
            12.0
        );
    }

    #[test]
    fn partial_config_uses_defaults_and_sanitizes() {
        let cfg = Config::from_json(
            r#"{"brake_offset_m": 10, "sample_hz": 0, "overlay": {"fps": 1000}}"#,
        )
        .unwrap();
        assert_eq!(cfg.brake_offset_m, 10.0);
        assert_eq!(cfg.sample_hz, 60.0);
        assert_eq!(cfg.overlay.fps, 144);
        assert_eq!(cfg.overlay.width, 480.0);
        assert!(cfg.enable_beeps);
        assert!(cfg.include_lift_zones);
        assert_eq!(cfg.overlay.background_alpha, 215);
        let faint = Config::from_json(r#"{"overlay": {"background_alpha": 10}}"#).unwrap();
        assert_eq!(faint.overlay.background_alpha, 120, "never invisible");
        assert!(Config::from_json("not json").is_err());
    }

    #[test]
    fn saving_overlay_position_preserves_unrecognized_settings() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"future_setting":{"enabled":true},"overlay":{"future_option":10,"x":1}}"#,
        )
        .unwrap();
        Config::save_overlay_geometry(&path, 120.0, 130.0, 555.0, 260.0).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        assert_eq!(saved["future_setting"]["enabled"], true);
        assert_eq!(saved["overlay"]["future_option"], 10);
        assert_eq!(saved["overlay"]["x"], 120.0);
    }

    #[test]
    fn save_roundtrip() {
        let directory = tempfile::tempdir().unwrap();
        let p = directory.path().join("config.json");
        let mut cfg = Config::default();
        cfg.overlay.x = 123.0;
        assert!(Config::load_file(&p).unwrap().is_none());
        cfg.save_new(&p).unwrap();
        assert!(Config::default().save_new(&p).is_err());
        assert_eq!(Config::load_file(&p).unwrap(), Some(cfg.clone()));
        cfg.overlay.x = 321.0;
        cfg.save(&p).unwrap();
        assert_eq!(Config::load_file(&p).unwrap(), Some(cfg));
    }
}
