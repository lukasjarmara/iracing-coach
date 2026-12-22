//! A debrief lap picked as the overlay's reference for one car and track. The coach finds it
//! by `(CarID, TrackID)`, so it never plays beeps from another track.

use super::ibt::types::ResampledLap;
use crate::config::Config;
use crate::engine::{chosen_reference_path, fits_track, Reference};
use crate::telemetry::{self, Sample};
use anyhow::{ensure, Context, Result};
use std::path::{Path, PathBuf};

/// The lap in the coach's reference CSV format.
pub fn lap_csv(lap: &ResampledLap) -> String {
    let last = lap.bins.saturating_sub(1).max(1) as f64;
    let samples: Vec<Sample> = (0..lap.bins)
        .map(|b| Sample {
            dist: b as f64 / last,
            speed_ms: lap.speed_kph[b] / 3.6,
            brake: lap.brake_pct[b] / 100.0,
            throttle: lap.throttle_pct[b] / 100.0,
            steer_rad: lap.steering_deg[b].to_radians(),
            gear: i32::from(lap.gear[b]),
            lat_accel: lap.lat_g[b] * 9.80665,
            abs_active: lap.abs_active.as_ref().map(|abs| abs[b]),
            elapsed_s: f64::from(lap.elapsed_time[b]),
        })
        .collect();
    telemetry::lap_csv(&samples)
}

fn label_path(csv: &Path) -> PathBuf {
    csv.with_extension("txt")
}

/// Saves `lap` as the overlay reference for `combo` (`(car_id, track_id)`).
pub fn choose(cache_dir: &Path, combo: (i32, i32), lap: &ResampledLap, label: &str) -> Result<()> {
    publish(cache_dir, combo, label, |staged| {
        Ok(std::fs::write(staged, lap_csv(lap))?)
    })
}

/// Saves the lap in `csv` (a Garage 61 export or a lap saved by the coach) as the overlay
/// reference for `combo`, on a track of `track_length_m`. `hz` is for a lap without times.
pub fn choose_csv(
    cache_dir: &Path,
    combo: (i32, i32),
    track_length_m: Option<f64>,
    hz: f64,
    csv: &Path,
    label: &str,
) -> Result<()> {
    ensure!(
        fits_track(csv, hz, track_length_m),
        "{label} is a lap of another track"
    );
    publish(cache_dir, combo, label, |staged| {
        std::fs::copy(csv, staged).with_context(|| format!("copying {}", csv.display()))?;
        Ok(())
    })
}

fn publish(
    cache_dir: &Path,
    combo: (i32, i32),
    label: &str,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    std::fs::create_dir_all(cache_dir)
        .with_context(|| format!("creating {}", cache_dir.display()))?;
    let path = chosen_reference_path(cache_dir, combo.0, combo.1);
    let staged = path.with_extension("new");
    write(&staged)?;
    if let Err(e) = Reference::load(&staged, None, &Config::default(), None) {
        let _ = std::fs::remove_file(&staged);
        return Err(e.context("This lap cannot be used on the overlay"));
    }
    std::fs::rename(&staged, &path)?;
    std::fs::write(label_path(&path), label)?;
    Ok(())
}

/// What the overlay shows for `combo`, when a lap was picked.
pub fn chosen_label(cache_dir: &Path, combo: (i32, i32)) -> Option<String> {
    let path = chosen_reference_path(cache_dir, combo.0, combo.1);
    path.is_file()
        .then(|| std::fs::read_to_string(label_path(&path)).unwrap_or_else(|_| "Picked lap".into()))
}

/// Back to the automatic reference (Garage 61 or the configured CSV).
pub fn clear(cache_dir: &Path, combo: (i32, i32)) -> Result<()> {
    let path = chosen_reference_path(cache_dir, combo.0, combo.1);
    for p in [label_path(&path), path] {
        match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}
