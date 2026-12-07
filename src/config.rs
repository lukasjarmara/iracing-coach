//! JSON configuration (`config.json`), every field optional.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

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
    /// Background opacity 0..255.
    pub background_alpha: u8,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        OverlayConfig {
            x: 40.0,
            y: 40.0,
            width: 560.0,
            height: 220.0,
            fps: 30,
            trace_seconds: 7.0,
            background_alpha: 150,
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
    pub include_light_zones: bool,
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
            enable_beeps: true,
            enable_voice_coach: true,
            g61_target_rank: 5,
            g61_max_age: Some(-1),
            reference_csv: None,
            cache_dir: "cache".to_string(),
            sample_hz: crate::telemetry::DEFAULT_HZ,
            overlay: OverlayConfig::default(),
        }
    }
}

impl Config {
    /// Load `path` if it exists (defaults otherwise), then apply environment overrides
    /// `GARAGE61_TOKEN` and `NVIDIA_NIM_API_KEY` / `NIM_API_KEY`.
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg = if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            Self::from_json(&text).with_context(|| format!("parsing {}", path.display()))?
        } else {
            Config::default()
        };
        cfg.apply_env();
        Ok(cfg)
    }

    pub fn from_json(text: &str) -> Result<Self> {
        let mut cfg: Config = serde_json::from_str(text)?;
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
        self.overlay.fps = self.overlay.fps.clamp(5, 144);
        self.overlay.width = self.overlay.width.max(200.0);
        self.overlay.height = self.overlay.height.max(100.0);
        self.overlay.trace_seconds = self.overlay.trace_seconds.clamp(2.0, 30.0);
    }

    /// Save (used by `--unlock-overlay` to persist the window position).
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(path, text + "\n").with_context(|| format!("writing {}", path.display()))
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
        let mut on_disk = if path.exists() {
            Self::from_json(&std::fs::read_to_string(path)?)?
        } else {
            Config::default()
        };
        on_disk.overlay.x = x;
        on_disk.overlay.y = y;
        on_disk.overlay.width = width.max(200.0);
        on_disk.overlay.height = height.max(100.0);
        on_disk.save(path)
    }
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
        assert_eq!(cfg.overlay.width, 560.0);
        assert!(cfg.enable_beeps);
        assert!(Config::from_json("not json").is_err());
    }

    #[test]
    fn save_roundtrip() {
        let p = std::env::temp_dir().join(format!("iracing-coach-cfg-{}.json", std::process::id()));
        let mut cfg = Config::default();
        cfg.overlay.x = 123.0;
        cfg.save(&p).unwrap();
        let back = Config::from_json(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(back, cfg);
        let _ = std::fs::remove_file(&p);
    }
}
