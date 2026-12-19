//! A debrief lap picked as the overlay's reference for one car and track. The coach finds it
//! by `(CarID, TrackID)`, so it never plays beeps from another track.

use super::ibt::types::ResampledLap;
use crate::config::Config;
use crate::engine::{chosen_reference_path, Reference};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The lap in the coach's reference CSV format.
pub fn lap_csv(lap: &ResampledLap) -> String {
    let mut out = String::from(
        "Speed,LapDistPct,Brake,Throttle,SteeringWheelAngle,Gear,LatAccel,LapCurrentLapTime",
    );
    // Without the channel the column stays out: the coach must not read it as "no ABS used".
    out.push_str(if lap.abs_active.is_some() {
        ",ABSActive\n"
    } else {
        "\n"
    });
    let last = lap.bins.saturating_sub(1).max(1) as f64;
    for b in 0..lap.bins {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{}",
            lap.speed_kph[b] / 3.6,
            b as f64 / last,
            lap.brake_pct[b] / 100.0,
            lap.throttle_pct[b] / 100.0,
            lap.steering_deg[b].to_radians(),
            lap.gear[b],
            lap.lat_g[b] * 9.80665,
            lap.elapsed_time[b],
        ));
        if let Some(abs) = &lap.abs_active {
            out.push_str(if abs[b] { ",1" } else { ",0" });
        }
        out.push('\n');
    }
    out
}

fn label_path(csv: &Path) -> PathBuf {
    csv.with_extension("txt")
}

/// Saves `lap` as the overlay reference for `combo` (`(car_id, track_id)`).
pub fn choose(cache_dir: &Path, combo: (i32, i32), lap: &ResampledLap, label: &str) -> Result<()> {
    std::fs::create_dir_all(cache_dir)
        .with_context(|| format!("creating {}", cache_dir.display()))?;
    let path = chosen_reference_path(cache_dir, combo.0, combo.1);
    let staged = path.with_extension("new");
    std::fs::write(&staged, lap_csv(lap))?;
    if let Err(e) = Reference::load(&staged, None, &Config::default()) {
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
