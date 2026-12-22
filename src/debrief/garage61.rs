//! Garage 61 telemetry importer:
//! - Parses Garage 61 exported `.csv` lap telemetry files (auto-detecting 0..1 vs 0..100 and m/s vs km/h).
//! - Fetches lap CSV directly from the Garage 61 REST API (`https://garage61.net/api/v1/laps/{id}/csv`)
//!   using a Personal Access Token (`Authorization: Bearer <token>`).
//! - Supports loading one or more Garage 61 CSV laps as a debrief session, OR overlaying a Garage 61
//!   lap as a pinned reference lap (`G61`) on top of an already-loaded `.ibt` stint.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::debrief::ibt::analyzer::{
    analyze_ibt, balance, comparable_laps, compute_dynamics_channels,
    compute_segments_and_envelope, estimate_steer_force_nm, fit_steering, resample_positions,
    RESAMPLE_BINS,
};
use crate::debrief::ibt::types::{
    DebriefAnalysis, IbtDiskSubHeader, IbtHeader, LapSummary, ParsedIbt, RawTelemetryChannels,
    ResampledLap, SessionMeta, G61_LAP,
};
use crate::garage61::token_is_sendable;
use crate::telemetry::{fit_to_line, lap_bounds, time_to_line};

/// Where a personal access token is requested and shown.
pub const G61_TOKEN_PAGE: &str = "https://garage61.net/developer/applications";
const G61_ME_URL: &str = "https://garage61.net/api/v1/me";
const DEFAULT_TRACK_LEN_METERS: f64 = 5000.0;

#[derive(Debug, Clone)]
pub struct G61LapSummary {
    pub id: String,
    pub lap_time_sec: f64,
    pub lap_number: i64,
    pub clean: bool,
    pub car_name: String,
    pub track_name: String,
    pub track_variant: String,
    pub start_time: String,
    pub track_id: i64,
    /// iRacing's own ID of the track and layout.
    pub iracing_track: Option<i32>,
    pub car_id: i64,
    pub driver_name: String,
    pub can_view_telemetry: bool,
    pub track_temp_c: Option<f64>,
    pub fuel_liters: Option<f64>,
    /// The event it was driven in, and the number of the session in that event.
    pub session: (String, i64),
    /// "Practice", "Qualifying", "Race", …
    pub session_name: &'static str,
}

impl G61LapSummary {
    /// The page of the Garage 61 website with everyone's laps of this track and car.
    pub fn laps_page(&self) -> String {
        format!(
            "https://garage61.net/app/laps/{}/{};a=-1;bw=0,;bp=,0",
            self.track_id, self.car_id
        )
    }
}

#[derive(Deserialize)]
struct ApiLapsResponse {
    items: Vec<ApiLapItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiLapItem {
    id: String,
    lap_time: f64,
    #[serde(default)]
    lap_number: i64,
    #[serde(default)]
    clean: bool,
    car: ApiCarInfo,
    track: ApiTrackInfo,
    #[serde(default)]
    start_time: String,
    #[serde(default)]
    driver: Option<ApiDriverInfo>,
    #[serde(default = "default_true")]
    can_view_telemetry: bool,
    #[serde(default)]
    track_temp: Option<f64>,
    #[serde(default)]
    fuel_level: Option<f64>,
    #[serde(default)]
    event: String,
    #[serde(default)]
    event_type: i64,
    #[serde(default)]
    session: i64,
    #[serde(default)]
    session_type: i64,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiDriverInfo {
    #[serde(default)]
    first_name: String,
    #[serde(default)]
    last_name: String,
}

#[derive(Deserialize)]
struct ApiCarInfo {
    #[serde(default)]
    id: i64,
    name: String,
}

#[derive(Deserialize)]
struct ApiTrackInfo {
    #[serde(default)]
    id: i64,
    name: String,
    #[serde(default)]
    variant: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    platform_id: String,
}

/// A request to Garage 61 that gives up instead of waiting forever.
fn g61_get(url: &str, token: &str) -> Result<ureq::Request, String> {
    let token = token.trim();
    if !token_is_sendable(token) {
        return Err(
            "The Garage 61 token has a character that can't be in a token. \
                    Copy it again from your application's page."
                .to_string(),
        );
    }
    Ok(ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout(Duration::from_secs(30))
        .build()
        .get(url)
        .set("Authorization", &format!("Bearer {}", token))
        .set("Accept", "application/json"))
}

/// What every request says when the saved token no longer works.
pub const TOKEN_REJECTED: &str = "Garage 61 rejected your saved token. Enter a new one.";

/// Asks Garage 61 whether it accepts this personal access token.
pub fn check_g61_token(token: &str) -> Result<(), String> {
    check_token_at(G61_ME_URL, token)
}

fn check_token_at(url: &str, token: &str) -> Result<(), String> {
    g61_get(url, token)?
        .call()
        .map(|_| ())
        .map_err(|e| match e {
            ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => {
                "Garage 61 rejected that token. Copy it again from your application's page."
                    .to_string()
            }
            other => format!("Could not check the token with Garage 61: {}", other),
        })
}

pub fn parse_g61_laps_json(json: &str) -> Result<Vec<G61LapSummary>, String> {
    let parsed: ApiLapsResponse =
        serde_json::from_str(json).map_err(|e| format!("Invalid Garage 61 /laps JSON: {}", e))?;
    Ok(parsed
        .items
        .into_iter()
        .map(|it| G61LapSummary {
            id: it.id,
            lap_time_sec: it.lap_time,
            lap_number: it.lap_number,
            clean: it.clean,
            track_id: it.track.id,
            iracing_track: (it.track.platform == "iracing")
                .then(|| it.track.platform_id.parse().ok())
                .flatten(),
            car_id: it.car.id,
            car_name: it.car.name,
            track_name: it.track.name,
            track_variant: it.track.variant,
            start_time: it.start_time,
            driver_name: it
                .driver
                .map(|d| {
                    format!("{} {}", d.first_name, d.last_name)
                        .trim()
                        .to_string()
                })
                .unwrap_or_default(),
            can_view_telemetry: it.can_view_telemetry,
            track_temp_c: it.track_temp,
            fuel_liters: it.fuel_level,
            session: (it.event, it.session),
            session_name: match (it.event_type, it.session_type) {
                (3, _) => "Testing",
                (4, _) => "Time trial",
                (5, _) => "Time attack",
                (_, 1) => "Practice",
                (_, 2) => "Qualifying",
                (_, 3) => "Race",
                _ => "Session",
            },
        })
        .collect())
}

#[derive(Deserialize)]
struct ApiStatsResponse {
    #[serde(rename = "drivingStatistics", default)]
    driving_statistics: Vec<ApiStatItem>,
}

/// One car, track and day of driving.
#[derive(Deserialize)]
struct ApiStatItem {
    /// `2026-12-19`
    #[serde(default)]
    day: String,
    track: i64,
    car: i64,
    #[serde(rename = "cleanLapsDriven", default)]
    clean_laps: i64,
}

/// How many car and track combinations "My recent laps" goes back.
const RECENT_COMBOS: usize = 8;
/// The most laps Garage 61 sends at once.
const LAPS_PAGE: usize = 1000;

/// The search for your clean laps of the combinations you drove last, as a `/laps` query.
/// Garage 61 promises no order for the statistics, so the day decides.
fn recent_laps_query(stats_json: &str) -> Result<Option<String>, String> {
    let stats: ApiStatsResponse = serde_json::from_str(stats_json)
        .map_err(|e| format!("Invalid Garage 61 statistics JSON: {}", e))?;
    let mut driven = stats.driving_statistics;
    driven.retain(|s| s.clean_laps > 0);
    driven.sort_by(|a, b| b.day.cmp(&a.day));
    let mut combos: Vec<&ApiStatItem> = Vec::new();
    for s in &driven {
        if !combos.iter().any(|c| (c.track, c.car) == (s.track, s.car)) {
            combos.push(s);
        }
    }
    combos.truncate(RECENT_COMBOS);
    let Some(oldest) = combos.last() else {
        return Ok(None);
    };
    let ids = |id: fn(&ApiStatItem) -> i64| {
        let mut ids: Vec<i64> = combos.iter().map(|c| id(c)).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    // Without `after`, the fastest laps of all time would fill the list.
    Ok(Some(format!(
        "drivers=me&tracks={}&cars={}&group=none&after={}T00:00:00Z&limit={LAPS_PAGE}",
        ids(|c| c.track),
        ids(|c| c.car),
        oldest.day
    )))
}

/// Groups laps by track and car: the group driven last comes first, and so does the last lap
/// in each group.
fn newest_first(mut laps: Vec<G61LapSummary>) -> Vec<G61LapSummary> {
    let combo = |l: &G61LapSummary| (l.track_id, l.car_id);
    let mut last_driven: HashMap<(i64, i64), String> = HashMap::new();
    for l in &laps {
        let last = last_driven.entry(combo(l)).or_default();
        if l.start_time > *last {
            last.clone_from(&l.start_time);
        }
    }
    laps.sort_by(|a, b| {
        (&last_driven[&combo(b)], combo(b), &b.start_time).cmp(&(
            &last_driven[&combo(a)],
            combo(a),
            &a.start_time,
        ))
    });
    laps
}

/// Your clean laps of the cars and tracks you drove last, see `newest_first`.
pub fn list_g61_laps(bearer_token: &str) -> Result<Vec<G61LapSummary>, String> {
    let token = bearer_token.trim();
    if token.is_empty() {
        return Err("Garage 61 token is required.".to_string());
    }

    // `/laps` needs to know the tracks.
    let stats = g61_get("https://garage61.net/api/v1/me/statistics", token)?
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => TOKEN_REJECTED.to_string(),
            other => format!("Failed fetching Garage 61 statistics: {}", other),
        })?
        .into_string()
        .map_err(|e| format!("Failed reading Garage 61 statistics: {}", e))?;
    let Some(query) = recent_laps_query(&stats)? else {
        return Ok(Vec::new());
    };
    // The fastest come first, so the newest can be on any page.
    let mut laps = Vec::new();
    loop {
        let offset = laps.len();
        let url = format!("https://garage61.net/api/v1/laps?{query}&offset={offset}");
        let body = g61_get(&url, token)?
            .call()
            .map_err(|e| format!("Failed listing Garage 61 laps: {}", e))?
            .into_string()
            .map_err(|e| format!("Failed reading Garage 61 /laps body: {}", e))?;
        let page = parse_g61_laps_json(&body)?;
        let last = page.len() < LAPS_PAGE;
        laps.extend(page);
        if last {
            return Ok(newest_first(laps));
        }
    }
}

/// Fastest lap per driver on one track + car combination, among the laps this token may see
/// (you and your teammates, or everyone visible if the app is approved for global search).
/// Laps whose telemetry is hidden from you are dropped, since they cannot be overlaid.
pub fn list_g61_fast_laps(
    bearer_token: &str,
    track_id: i64,
    car_id: i64,
    limit: usize,
) -> Result<Vec<G61LapSummary>, String> {
    let token = bearer_token.trim();
    if token.is_empty() {
        return Err("Garage 61 token is required.".to_string());
    }
    let url = format!(
        "https://garage61.net/api/v1/laps?tracks={}&cars={}&group=driver&limit=200",
        track_id, car_id
    );
    let resp = g61_get(&url, token)?
        .call()
        .map_err(|e| format!("Failed listing Garage 61 fast laps: {}", e))?;
    let body = resp
        .into_string()
        .map_err(|e| format!("Failed reading Garage 61 /laps body: {}", e))?;
    Ok(fastest_with_telemetry(parse_g61_laps_json(&body)?, limit))
}

pub fn fastest_with_telemetry(mut laps: Vec<G61LapSummary>, limit: usize) -> Vec<G61LapSummary> {
    laps.retain(|l| l.can_view_telemetry && l.lap_time_sec > 0.0);
    laps.sort_by(|a, b| a.lap_time_sec.total_cmp(&b.lap_time_sec));
    laps.truncate(limit);
    laps
}

/// Extracts a Garage 61 lap ID from either a raw ID or a full Garage 61 URL
/// (e.g. `https://garage61.net/app/driving/laps/01J9XYZ...`).
pub fn extract_lap_id(input: &str) -> Result<String, String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Enter a Garage 61 lap ID or lap URL.".to_string());
    }
    if let Some(after) = trimmed.rsplit("/laps/").next() {
        let id = after.split(['?', '#', '/']).next().unwrap_or("").trim();
        if !id.is_empty() && trimmed.contains("/laps/") {
            return Ok(id.to_string());
        }
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Ok(trimmed.to_string());
    }
    Err(format!(
        "Could not parse a Garage 61 lap ID from '{}'. Paste a lap ID or https://garage61.net/.../laps/<id> URL.",
        trimmed
    ))
}

/// Whether a Garage 61 lap was driven in the car with this iRacing `CarID`. `g61_car` is
/// Garage 61's own ID of the lap's car, when a lap list already gave it.
pub fn lap_is_from_car(
    lap_id: &str,
    g61_car: Option<i64>,
    iracing_car: i32,
    bearer_token: &str,
) -> Result<bool, String> {
    let get = |path: &str| -> Result<serde_json::Value, String> {
        g61_get(&format!("https://garage61.net/api/v1{path}"), bearer_token)?
            .call()
            .map_err(|e| e.to_string())?
            .into_json()
            .map_err(|e| e.to_string())
    };
    let g61_car = match g61_car {
        Some(id) => id,
        None => get(&format!("/laps/{lap_id}"))?["car"]["id"]
            .as_i64()
            .ok_or("the lap names no car")?,
    };
    let expected = crate::garage61::match_platform_id(&get("/cars")?, iracing_car, "car")
        .map_err(|e| format!("{e:#}"))?;
    Ok(expected == g61_car.to_string())
}

/// Fetches raw telemetry CSV for a lap from the Garage 61 API.
pub fn fetch_g61_lap_csv(
    lap_id_or_url: &str,
    bearer_token: &str,
) -> Result<(String, String), String> {
    let lap_id = extract_lap_id(lap_id_or_url)?;
    let token = bearer_token.trim();
    if token.is_empty() {
        return Err(
            "Garage 61 API token is required (or set GARAGE61_TOKEN environment variable)."
                .to_string(),
        );
    }

    let url = format!("https://garage61.net/api/v1/laps/{}/csv", lap_id);
    let resp = g61_get(&url, token)?
        .set("Accept", "text/csv, text/plain, */*")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(401, _) => TOKEN_REJECTED.to_string(),
            ureq::Error::Status(403, _) => {
                "Garage 61 does not let your token open this lap's telemetry.".to_string()
            }
            ureq::Error::Status(404, _) => {
                format!("Garage 61 lap '{}' was not found (404).", lap_id)
            }
            other => format!("Garage 61 API request failed: {}", other),
        })?;

    let csv_text = resp
        .into_string()
        .map_err(|e| format!("Failed reading Garage 61 CSV response: {}", e))?;

    if csv_text.trim().is_empty() {
        return Err(format!(
            "Garage 61 returned empty CSV for lap '{}'.",
            lap_id
        ));
    }

    Ok((lap_id, csv_text))
}

struct ParsedCsvLap {
    lap_number: i32,
    sample_count: usize,
    session_time: Vec<f64>,
    lap_dist_pct: Vec<f32>,
    speed_ms: Vec<f32>,
    throttle: Vec<f32>,
    brake: Vec<f32>,
    steering_rad: Vec<f32>,
    steer_torque_nm: Option<Vec<f32>>,
    lat_accel: Option<Vec<f32>>,
    yaw_rate: Option<Vec<f32>>,
    abs_active: Option<Vec<bool>>,
    gear: Vec<i32>,
    rpm: Vec<f32>,
    lat: Option<Vec<f64>>,
    lon: Option<Vec<f64>>,
    track_length_meters: f64,
    lap_time_sec: f64,
    /// Both ends of the file reach the line.
    complete: bool,
    missing_optional: Vec<String>,
}

fn find_col(cols: &HashMap<String, usize>, candidates: &[&str]) -> Option<usize> {
    for &c in candidates {
        if let Some(&idx) = cols.get(&c.to_ascii_lowercase()) {
            return Some(idx);
        }
    }
    None
}

fn parse_f64_cell(parts: &[&str], idx: Option<usize>) -> Option<f64> {
    idx.and_then(|i| parts.get(i))
        .and_then(|s| s.trim().parse::<f64>().ok())
}

fn parse_single_g61_csv(
    csv_text: &str,
    lap_number: i32,
    track_length_meters: f64,
) -> Result<ParsedCsvLap, String> {
    let mut lines = csv_text.lines().map(str::trim).filter(|l| !l.is_empty());

    let header_line = lines
        .next()
        .ok_or_else(|| "Garage 61 CSV file is empty.".to_string())?;
    let header_clean = header_line.trim_start_matches('\u{feff}');
    let sep = if header_clean.contains(';') && !header_clean.contains(',') {
        ';'
    } else {
        ','
    };

    let mut cols = HashMap::new();
    for (idx, raw) in header_clean.split(sep).enumerate() {
        let key = raw.trim().trim_matches('"').to_ascii_lowercase();
        cols.insert(key, idx);
    }

    let c_dist = find_col(
        &cols,
        &["lapdistpct", "lap_dist_pct", "distpct", "distancepct"],
    )
    .ok_or_else(|| "Missing required 'LapDistPct' column in Garage 61 CSV.".to_string())?;
    let c_speed = find_col(&cols, &["speed", "speedkph", "speed_kph", "velocity"])
        .ok_or_else(|| "Missing required 'Speed' column in Garage 61 CSV.".to_string())?;

    let c_time = find_col(
        &cols,
        &[
            "sessiontime",
            "lapcurrentlaptime",
            "time",
            "laptime",
            "elapsed",
        ],
    );
    let c_throttle = find_col(&cols, &["throttle", "throttlepct"]);
    let c_brake = find_col(&cols, &["brake", "brakepct"]);
    let c_steer = find_col(&cols, &["steeringwheelangle", "steering", "steer"]);
    let c_steer_torque = find_col(
        &cols,
        &[
            "steeringwheeltorque",
            "steerforce",
            "steer_force",
            "ffbtorque",
        ],
    );
    let c_lat_accel = find_col(&cols, &["lataccel", "lat_accel", "lateralaccel"]);
    let c_yaw_rate = find_col(&cols, &["yawrate", "yaw_rate"]);
    let c_abs = find_col(&cols, &["absactive", "brakeabsactive"]);
    let c_gear = find_col(&cols, &["gear"]);
    let c_rpm = find_col(&cols, &["rpm"]);
    let c_lat = find_col(&cols, &["lat", "latitude"]);
    let c_lon = find_col(&cols, &["lon", "lng", "longitude"]);

    let mut raw_dist = Vec::new();
    let mut raw_speed = Vec::new();
    let mut raw_time = Vec::new();
    let mut raw_throttle = Vec::new();
    let mut raw_brake = Vec::new();
    let mut raw_steer = Vec::new();
    let mut raw_steer_torque = c_steer_torque.map(|_| Vec::new());
    let mut raw_lat_accel = c_lat_accel.map(|_| Vec::new());
    let mut raw_yaw_rate = c_yaw_rate.map(|_| Vec::new());
    let mut abs_active = c_abs.map(|_| Vec::new());
    let mut raw_gear = Vec::new();
    let mut raw_rpm = Vec::new();
    let mut raw_lat = if c_lat.is_some() && c_lon.is_some() {
        Some(Vec::new())
    } else {
        None
    };
    let mut raw_lon = if c_lat.is_some() && c_lon.is_some() {
        Some(Vec::new())
    } else {
        None
    };

    let rows: Vec<(f64, f64, Vec<&str>)> = lines
        .filter_map(|line| {
            let parts: Vec<&str> = line.split(sep).collect();
            let d = parse_f64_cell(&parts, Some(c_dist))?;
            let s = parse_f64_cell(&parts, Some(c_speed))?;
            Some((d, s, parts))
        })
        .collect();
    let max_dist = rows.iter().map(|r| r.0).fold(0.0f64, f64::max);
    let dist_scale = if max_dist > 1.5 { 100.0 } else { 1.0 };
    let dist: Vec<f64> = rows.iter().map(|r| r.0 / dist_scale).collect();
    // A file can start just before the line or run past it.
    let (first, end) = lap_bounds(&dist);

    for (d, s, parts) in rows.into_iter().take(end).skip(first) {
        raw_dist.push(d);
        raw_speed.push(s);
        if let Some(t) = parse_f64_cell(&parts, c_time) {
            raw_time.push(t);
        }
        raw_throttle.push(parse_f64_cell(&parts, c_throttle).unwrap_or(0.0));
        raw_brake.push(parse_f64_cell(&parts, c_brake).unwrap_or(0.0));
        raw_steer.push(parse_f64_cell(&parts, c_steer).unwrap_or(0.0));
        if let Some(st_v) = raw_steer_torque.as_mut() {
            st_v.push(parse_f64_cell(&parts, c_steer_torque).unwrap_or(0.0) as f32);
        }
        if let Some(la_v) = raw_lat_accel.as_mut() {
            la_v.push(parse_f64_cell(&parts, c_lat_accel).unwrap_or(0.0) as f32);
        }
        if let Some(yr_v) = raw_yaw_rate.as_mut() {
            yr_v.push(parse_f64_cell(&parts, c_yaw_rate).unwrap_or(0.0) as f32);
        }
        if let (Some(out), Some(i)) = (abs_active.as_mut(), c_abs) {
            out.push(
                parts
                    .get(i)
                    .is_some_and(|v| crate::telemetry::parse_bool(v.trim_matches('"'))),
            );
        }
        raw_gear.push(parse_f64_cell(&parts, c_gear).unwrap_or(0.0).round() as i32);
        raw_rpm.push(parse_f64_cell(&parts, c_rpm).unwrap_or(0.0) as f32);

        if let (Some(lat_v), Some(lon_v)) = (raw_lat.as_mut(), raw_lon.as_mut()) {
            lat_v.push(parse_f64_cell(&parts, c_lat).unwrap_or(0.0));
            lon_v.push(parse_f64_cell(&parts, c_lon).unwrap_or(0.0));
        }
    }

    let n = raw_dist.len();
    if n < 10 {
        return Err(format!("Garage 61 CSV has too few telemetry rows ({}).", n));
    }

    // Auto-detect units
    let lap_dist_pct: Vec<f32> = raw_dist
        .iter()
        .map(|&d| (d / dist_scale).clamp(0.0, 1.0) as f32)
        .collect();

    let max_speed = raw_speed.iter().copied().fold(0.0f64, f64::max);
    let speed_is_kph = max_speed > 115.0; // >115 m/s = 414 km/h, so values >115 are km/h
    let speed_ms: Vec<f32> = raw_speed
        .iter()
        .map(|&s| (if speed_is_kph { s / 3.6 } else { s }).max(0.1) as f32)
        .collect();

    let max_thr = raw_throttle.iter().copied().fold(0.0f64, f64::max);
    let thr_scale = if max_thr > 1.5 { 100.0 } else { 1.0 };
    let throttle: Vec<f32> = raw_throttle
        .iter()
        .map(|&v| (v / thr_scale).clamp(0.0, 1.0) as f32)
        .collect();

    let max_brk = raw_brake.iter().copied().fold(0.0f64, f64::max);
    let brk_scale = if max_brk > 1.5 { 100.0 } else { 1.0 };
    let brake: Vec<f32> = raw_brake
        .iter()
        .map(|&v| (v / brk_scale).clamp(0.0, 1.0) as f32)
        .collect();

    let max_abs_steer = raw_steer.iter().map(|v| v.abs()).fold(0.0f64, f64::max);
    let steer_is_deg = max_abs_steer > 7.5;
    let steering_rad: Vec<f32> = raw_steer
        .iter()
        .map(|&v| (if steer_is_deg { v.to_radians() } else { v }) as f32)
        .collect();

    // Estimate real track length in meters from GPS Lat/Lon when available
    let effective_track_len = if let (Some(ref lats), Some(ref lons)) = (&raw_lat, &raw_lon) {
        let mut sum = 0.0f64;
        for i in 1..n {
            if lats[i].abs() > 1e-4 && lats[i - 1].abs() > 1e-4 {
                let cos_lat = ((lats[i] + lats[i - 1]) * 0.5).to_radians().cos();
                let dx = (lons[i] - lons[i - 1]) * cos_lat * 111_320.0;
                let dy = (lats[i] - lats[i - 1]) * 111_320.0;
                let seg = dx.hypot(dy);
                if seg < 100.0 {
                    sum += seg;
                }
            }
        }
        if sum > 400.0 {
            sum.round()
        } else {
            track_length_meters
        }
    } else {
        track_length_meters
    };

    // Garage 61 exports have no time, but a row for every 1/60 s.
    let mut session_time: Vec<f64> = if raw_time.len() == n && raw_time[n - 1] > raw_time[0] + 1.0 {
        let t0 = raw_time[0];
        raw_time.iter().map(|&t| t - t0).collect()
    } else {
        (0..n).map(|i| i as f64 / 60.0).collect()
    };

    // Times count from the line, which is up to one sample before the first row.
    let step = |i: usize| {
        let d = lap_dist_pct[i] - lap_dist_pct[i - 1];
        (d, session_time[i] - session_time[i - 1])
    };
    let ((d0, t0), (d1, t1)) = (step(1), step(n - 1));
    let before = time_to_line(lap_dist_pct[0], d0, t0);
    let after = time_to_line(1.0 - lap_dist_pct[n - 1], d1, t1);
    let complete = before.is_some() && after.is_some();
    for t in &mut session_time {
        *t += before.unwrap_or(0.0);
    }
    let lap_time_sec = session_time[n - 1] + after.unwrap_or(0.0);

    let mut missing_optional = Vec::new();
    if c_throttle.is_none() {
        missing_optional.push("Throttle".to_string());
    }
    if c_brake.is_none() {
        missing_optional.push("Brake".to_string());
    }
    if c_steer.is_none() {
        missing_optional.push("SteeringWheelAngle".to_string());
    }
    if c_gear.is_none() {
        missing_optional.push("Gear".to_string());
    }
    if c_lat.is_none() || c_lon.is_none() {
        missing_optional.push("Lat/Lon".to_string());
    }

    Ok(ParsedCsvLap {
        lap_number,
        sample_count: n,
        session_time,
        lap_dist_pct,
        speed_ms,
        throttle,
        brake,
        steering_rad,
        steer_torque_nm: raw_steer_torque,
        lat_accel: raw_lat_accel,
        yaw_rate: raw_yaw_rate,
        abs_active,
        gear: raw_gear,
        rpm: raw_rpm,
        lat: raw_lat,
        lon: raw_lon,
        track_length_meters: effective_track_len,
        lap_time_sec,
        complete,
        missing_optional,
    })
}

/// Parses one or more Garage 61 `.csv` files into a full `DebriefAnalysis`.
pub fn parse_g61_csv_files(paths: &[&Path]) -> Result<(DebriefAnalysis, u64), String> {
    if paths.is_empty() {
        return Err("No Garage 61 CSV files provided.".to_string());
    }
    let mut texts = Vec::with_capacity(paths.len());
    let mut total_bytes = 0u64;
    for path in paths {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("Failed reading {}: {}", path.display(), e))?;
        total_bytes += text.len() as u64;
        let label = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Garage 61 Lap")
            .to_string();
        texts.push((label, text));
    }
    let analysis = analyze_g61_csv_laps(&texts, DEFAULT_TRACK_LEN_METERS)?;
    Ok((analysis, total_bytes))
}

/// Builds a `DebriefAnalysis` from one or more `(label, csv_text)` Garage 61 laps.
pub fn analyze_g61_csv_laps(
    laps_in: &[(String, String)],
    track_length_meters: f64,
) -> Result<DebriefAnalysis, String> {
    let numbered: Vec<(i32, &str)> = (1..).zip(laps_in.iter().map(|l| l.1.as_str())).collect();
    let mut analysis = analyze_g61_stint(&numbered, track_length_meters)?;
    if let [(label, _)] = laps_in {
        analysis.meta.track_name = format!("Garage 61 — {label}");
    }
    Ok(analysis)
}

/// Builds a `DebriefAnalysis` from the CSVs of one session's laps, by ascending lap number.
pub fn analyze_g61_stint(
    laps_in: &[(i32, &str)],
    track_length_meters: f64,
) -> Result<DebriefAnalysis, String> {
    let mut parsed_laps = Vec::with_capacity(laps_in.len());
    for (number, csv) in laps_in {
        parsed_laps.push(parse_single_g61_csv(csv, *number, track_length_meters)?);
    }

    let total_samples: usize = parsed_laps.iter().map(|l| l.sample_count).sum();
    let mut session_time = Vec::with_capacity(total_samples);
    let mut lap = Vec::with_capacity(total_samples);
    let mut lap_dist_pct = Vec::with_capacity(total_samples);
    let mut speed = Vec::with_capacity(total_samples);
    let mut throttle = Vec::with_capacity(total_samples);
    let mut brake = Vec::with_capacity(total_samples);
    let mut steering = Vec::with_capacity(total_samples);
    let mut gear = Vec::with_capacity(total_samples);
    let mut rpm = Vec::with_capacity(total_samples);

    let all_have_torque = parsed_laps.iter().all(|l| l.steer_torque_nm.is_some());
    let all_have_lat_accel = parsed_laps.iter().all(|l| l.lat_accel.is_some());
    let all_have_yaw_rate = parsed_laps.iter().all(|l| l.yaw_rate.is_some());
    let mut steer_torque_nm = if all_have_torque {
        Some(Vec::with_capacity(total_samples))
    } else {
        None
    };
    let mut lat_accel = if all_have_lat_accel {
        Some(Vec::with_capacity(total_samples))
    } else {
        None
    };
    let mut yaw_rate = if all_have_yaw_rate {
        Some(Vec::with_capacity(total_samples))
    } else {
        None
    };

    let all_have_gps = parsed_laps
        .iter()
        .all(|l| l.lat.is_some() && l.lon.is_some());
    let mut lat = if all_have_gps {
        Some(Vec::with_capacity(total_samples))
    } else {
        None
    };
    let mut lon = if all_have_gps {
        Some(Vec::with_capacity(total_samples))
    } else {
        None
    };

    let mut time_cursor = 0.0;
    for pl in &parsed_laps {
        for i in 0..pl.sample_count {
            session_time.push(time_cursor + pl.session_time[i]);
            lap.push(pl.lap_number);
            lap_dist_pct.push(pl.lap_dist_pct[i]);
            speed.push(pl.speed_ms[i]);
            throttle.push(pl.throttle[i]);
            brake.push(pl.brake[i]);
            steering.push(pl.steering_rad[i]);
            gear.push(pl.gear[i]);
            rpm.push(pl.rpm[i]);
            if let (Some(st_out), Some(st_in)) =
                (steer_torque_nm.as_mut(), pl.steer_torque_nm.as_ref())
            {
                st_out.push(st_in[i]);
            }
            if let (Some(la_out), Some(la_in)) = (lat_accel.as_mut(), pl.lat_accel.as_ref()) {
                la_out.push(la_in[i]);
            }
            if let (Some(yr_out), Some(yr_in)) = (yaw_rate.as_mut(), pl.yaw_rate.as_ref()) {
                yr_out.push(yr_in[i]);
            }
            if let (Some(la), Some(lo), Some(pla), Some(plo)) =
                (lat.as_mut(), lon.as_mut(), pl.lat.as_ref(), pl.lon.as_ref())
            {
                la.push(pla[i]);
                lo.push(plo[i]);
            }
        }
        time_cursor += pl.lap_time_sec + 1.0;
    }

    let track_name = format!("Garage 61 ({} imported laps)", laps_in.len());

    let missing_optional = parsed_laps
        .first()
        .map(|l| l.missing_optional.clone())
        .unwrap_or_default();

    let resolved_track_len = parsed_laps
        .first()
        .map(|l| l.track_length_meters)
        .unwrap_or(track_length_meters);

    let synthetic = ParsedIbt {
        header: IbtHeader {
            ver: 2,
            status: 1,
            tick_rate: 60,
            session_info_update: 1,
            session_info_len: 0,
            session_info_offset: 0,
            num_vars: 0,
            var_header_offset: 0,
            num_buf: 1,
            buf_len: 0,
            data_offset: 0,
        },
        disk_sub_header: IbtDiskSubHeader {
            session_start_date: 0,
            session_start_time: 0.0,
            session_end_time: time_cursor,
            session_lap_count: parsed_laps.len() as i32,
            session_record_count: total_samples as i32,
        },
        var_headers: Vec::new(),
        session_yaml: String::new(),
        meta: SessionMeta {
            track_name,
            track_config: String::new(),
            track_length_meters: resolved_track_len,
            car_name: "Garage 61 CSV".to_string(),
            driver_name: "Garage 61".to_string(),
            session_type: "Garage 61 Import".to_string(),
            session_types: Vec::new(),
            tick_rate: 60,
            record_count: total_samples,
            duration_sec: time_cursor,
            available_channels: vec![
                "LapDistPct".into(),
                "Speed".into(),
                "Throttle".into(),
                "Brake".into(),
                "SteeringWheelAngle".into(),
                "SteeringWheelTorque".into(),
                "Gear".into(),
            ],
            missing_optional_channels: missing_optional,
            max_ffb_nm: steer_torque_nm
                .as_ref()
                .map(|v| (v.iter().map(|x| x.abs()).fold(0.0f32, f32::max) * 1.05).max(18.0))
                .unwrap_or(25.0),
            steer_force_estimated: !all_have_torque,
            combo: None,
        },
        channels: RawTelemetryChannels {
            sample_count: total_samples,
            session_time,
            lap,
            lap_dist_pct,
            speed,
            throttle,
            brake,
            steering,
            gear,
            rpm,
            on_pit_road: vec![0; total_samples],
            incident_count: vec![0; total_samples],
            track_surface: vec![3; total_samples],
            fuel_level: vec![0.0; total_samples],
            track_temp_c: None,
            session_num: vec![0; total_samples],
            tow_time: vec![0.0; total_samples],
            steer_torque_nm,
            steer_pct_torque_sign: None,
            max_ffb_nm: None,
            lat_accel,
            yaw_rate,
            wind_along_ms: None,
            wheel_speeds: None,
            abs_active: parsed_laps
                .iter()
                .map(|l| l.abs_active.clone())
                .collect::<Option<Vec<_>>>()
                .map(|laps| laps.concat()),
            caution: None,
            slide_deg: None,
            lat,
            lon,
            dials: Default::default(),
        },
    };

    Ok(analyze_ibt(&synthetic))
}

/// Laps of one track layout are at most 20 m apart at the same part of the lap.
const OTHER_TRACK_M: f64 = 100.0;

/// Median distance between two laps' positions at the same part of the lap.
fn typical_distance_m(a: &[[f64; 2]], b: &[[f64; 2]]) -> f64 {
    let east = 111_320.0 * a[0][0].to_radians().cos();
    let apart: Vec<f64> = a
        .iter()
        .zip(b)
        .map(|(p, q)| ((q[1] - p[1]) * east).hypot((q[0] - p[0]) * 110_574.0))
        .collect();
    super::ibt::analyzer::median(&apart)
}

/// Resamples a single Garage 61 CSV lap and overlays it as Lap `0` (G61 Reference)
/// onto an existing `DebriefAnalysis`, recalculating all corner losses against it.
pub fn overlay_g61_reference_lap(
    analysis: &mut DebriefAnalysis,
    csv_text: &str,
) -> Result<i32, String> {
    let track_len = analysis.meta.track_length_meters;
    let parsed = parse_single_g61_csv(csv_text, 0, track_len)?;
    if !parsed.complete {
        return Err("This Garage 61 lap doesn't run from line to line.".to_string());
    }

    // Resample to RESAMPLE_BINS
    let mut dists = Vec::with_capacity(parsed.sample_count);
    let mut idxs = Vec::with_capacity(parsed.sample_count);
    let mut max_d = -1.0f32;
    for i in 0..parsed.sample_count {
        let d = parsed.lap_dist_pct[i];
        if (0.0..=1.0).contains(&d) && d > max_d {
            dists.push(d);
            idxs.push(i);
            max_d = d;
        }
    }
    if dists.len() < 2 {
        return Err("Garage 61 CSV lap does not span enough distance.".to_string());
    }

    let bins = RESAMPLE_BINS;
    let mut elapsed_time = vec![0.0f32; bins];
    let mut speed_kph = vec![0.0f32; bins];
    let mut throttle_pct = vec![0.0f32; bins];
    let mut brake_pct = vec![0.0f32; bins];
    let mut steering_deg = vec![0.0f32; bins];
    let mut steer_force_nm = vec![0.0f32; bins];
    let mut steer_force_pct = vec![0.0f32; bins];
    let mut rpm = vec![0.0f32; bins];
    let mut gear = vec![0i8; bins];
    let mut resampled_la = parsed.lat_accel.as_ref().map(|_| vec![0.0f32; bins]);
    let mut resampled_abs = parsed.abs_active.as_ref().map(|_| vec![false; bins]);
    let mut resampled_yr = parsed.yaw_rate.as_ref().map(|_| vec![0.0f32; bins]);
    let max_ffb = analysis.meta.max_ffb_nm.max(1.0);

    let mut cur = 0usize;
    for b in 0..bins {
        let target = b as f32 / (bins - 1) as f32;
        while cur + 2 < dists.len() && dists[cur + 1] < target {
            cur += 1;
        }
        let d0 = dists[cur];
        let d1 = dists[cur + 1];
        let i0 = idxs[cur];
        let i1 = idxs[cur + 1];
        let span = d1 - d0;
        let a = if span > 1e-7 {
            ((target - d0) / span).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let a64 = a as f64;
        let spd_ms = parsed.speed_ms[i0] * (1.0 - a) + parsed.speed_ms[i1] * a;
        let thr_01 = parsed.throttle[i0] * (1.0 - a) + parsed.throttle[i1] * a;
        let brk_01 = parsed.brake[i0] * (1.0 - a) + parsed.brake[i1] * a;
        let str_rad = parsed.steering_rad[i0] * (1.0 - a) + parsed.steering_rad[i1] * a;

        elapsed_time[b] =
            (parsed.session_time[i0] * (1.0 - a64) + parsed.session_time[i1] * a64) as f32;
        speed_kph[b] = spd_ms * 3.6;
        throttle_pct[b] = thr_01 * 100.0;
        brake_pct[b] = brk_01 * 100.0;
        steering_deg[b] = str_rad.to_degrees();

        let torque = if let Some(ref st) = parsed.steer_torque_nm {
            st[i0] * (1.0 - a) + st[i1] * a
        } else {
            let la = parsed
                .lat_accel
                .as_ref()
                .map(|v| v[i0] * (1.0 - a) + v[i1] * a);
            estimate_steer_force_nm(spd_ms, brk_01, thr_01, str_rad, la)
        };
        steer_force_nm[b] = torque;
        steer_force_pct[b] = (torque.abs() / max_ffb * 100.0).min(125.0);
        rpm[b] = parsed.rpm[i0] * (1.0 - a) + parsed.rpm[i1] * a;
        gear[b] = (if a < 0.5 {
            parsed.gear[i0]
        } else {
            parsed.gear[i1]
        })
        .clamp(-1, 8) as i8;
        if let (Some(out), Some(src)) = (resampled_la.as_mut(), parsed.lat_accel.as_ref()) {
            out[b] = src[i0] * (1.0 - a) + src[i1] * a;
        }
        if let (Some(out), Some(src)) = (resampled_abs.as_mut(), parsed.abs_active.as_ref()) {
            out[b] = src[if a < 0.5 { i0 } else { i1 }];
        }
        if let (Some(out), Some(src)) = (resampled_yr.as_mut(), parsed.yaw_rate.as_ref()) {
            out[b] = src[i0] * (1.0 - a) + src[i1] * a;
        }
    }

    let pos = resample_positions(parsed.lat.as_deref(), parsed.lon.as_deref(), &dists, &idxs);
    let own_pos = analysis
        .resampled_laps
        .iter()
        .filter(|(n, _)| **n != G61_LAP)
        .find_map(|(_, l)| l.pos.as_deref());
    if let (Some(a), Some(b)) = (own_pos, pos.as_deref()) {
        if typical_distance_m(a, b) > OTHER_TRACK_M {
            return Err("This lap is from another track or layout.".to_string());
        }
    }
    let at = |k: usize| (dists[k], parsed.session_time[idxs[k]]);
    fit_to_line(
        &mut elapsed_time,
        at(0),
        at(dists.len() - 1),
        parsed.lap_time_sec,
    );

    let (yaw_rate_deg_s, lat_g, rotation_deg_s2) = compute_dynamics_channels(
        &elapsed_time,
        &speed_kph,
        &steering_deg,
        &brake_pct,
        &throttle_pct,
        resampled_la.as_deref(),
        resampled_yr.as_deref(),
    );

    let max_spd = speed_kph.iter().copied().fold(0.0f32, f32::max);
    let min_spd = speed_kph.iter().copied().fold(f32::INFINITY, f32::min);

    let ref_lap_num = G61_LAP;
    let mut lap = ResampledLap {
        lap_number: ref_lap_num,
        bins,
        elapsed_time,
        speed_kph,
        throttle_pct,
        brake_pct,
        steering_deg,
        steer_force_nm,
        steer_force_pct,
        yaw_rate_deg_s,
        lat_g,
        balance_deg: None,
        rotation_deg_s2,
        rpm,
        gear,
        wind_along_ms: None,
        abs_active: resampled_abs,
        pos,
    };
    let stint_has_fit = analysis
        .resampled_laps
        .iter()
        .any(|(n, l)| *n != G61_LAP && l.balance_deg.is_some());
    if !stint_has_fit {
        analysis.steer_fit = None; // left by the Garage 61 lap this one replaces
    }
    if parsed.yaw_rate.is_some() && parsed.lat_accel.is_some() {
        // The stint's own car model, so both laps are judged alike.
        analysis.steer_fit = analysis
            .steer_fit
            .or_else(|| fit_steering(std::iter::once(&lap)));
        lap.balance_deg = analysis.steer_fit.map(|f| balance(&lap, f));
    }
    analysis.resampled_laps.insert(ref_lap_num, lap);

    // Replace an earlier import
    analysis.laps.retain(|l| l.lap_number != ref_lap_num);
    analysis.laps.insert(
        0,
        LapSummary {
            lap_number: ref_lap_num,
            lap_time_sec: parsed.lap_time_sec,
            delta_to_best_sec: 0.0,
            is_clean: true,
            exclude_reasons: Vec::new(),
            fuel_used_liters: None,
            fuel_start_liters: None,
            track_temp_c: None,
            dials: Default::default(),
            max_speed_kph: max_spd,
            min_speed_kph: if min_spd.is_finite() { min_spd } else { 0.0 },
        },
    );

    // Recalculate deltas against the new reference
    for l in &mut analysis.laps {
        l.delta_to_best_sec = l.lap_time_sec - parsed.lap_time_sec;
    }

    let own_laps = comparable_laps(&analysis.laps, &analysis.resampled_laps);
    let (segs, env, theo) = compute_segments_and_envelope(
        &analysis.resampled_laps,
        ref_lap_num,
        &own_laps,
        &analysis.turns,
        track_len,
    );
    analysis.segments = segs;
    analysis.envelope = env;
    analysis.theoretical_best_sec = theo;
    analysis.default_ref_lap = Some(ref_lap_num);
    analysis.picked_label = None;

    Ok(ref_lap_num)
}

/// Helper to export a `ResampledLap` as a Garage 61-compatible CSV string (used in tests & export).
#[allow(dead_code)]
pub fn lap_to_g61_csv(lap: &ResampledLap) -> String {
    let mut out =
        String::from("SessionTime,LapDistPct,Speed,Throttle,Brake,SteeringWheelAngle,Gear\n");
    for b in 0..lap.bins {
        let pct = b as f64 / (lap.bins - 1) as f64;
        out.push_str(&format!(
            "{:.4},{:.6},{:.3},{:.4},{:.4},{:.5},{}\n",
            lap.elapsed_time[b],
            pct,
            lap.speed_kph[b] / 3.6,
            lap.throttle_pct[b] / 100.0,
            lap.brake_pct[b] / 100.0,
            lap.steering_deg[b].to_radians(),
            lap.gear[b]
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn recent_laps_are_the_last_driven_not_the_fastest() {
        // Garage 61 sends the days in no particular order.
        let stats = r#"{"drivingStatistics":[
            {"day":"2026-12-14","track":451,"car":147,"lapsDriven":20,"cleanLapsDriven":12},
            {"day":"2026-12-19","track":7,"car":3,"lapsDriven":34,"cleanLapsDriven":28},
            {"day":"2026-12-18","track":9,"car":3,"lapsDriven":4,"cleanLapsDriven":0},
            {"day":"2026-12-17","track":7,"car":3,"lapsDriven":5,"cleanLapsDriven":5}]}"#;
        assert_eq!(
            recent_laps_query(stats).unwrap().unwrap(),
            "drivers=me&tracks=7,451&cars=3,147&group=none&after=2026-12-14T00:00:00Z&limit=1000"
        );
        assert_eq!(
            recent_laps_query(r#"{"drivingStatistics":[]}"#).unwrap(),
            None
        );

        // And the laps fastest first.
        let lap = |id: &str, time: f64, track: i64, start: &str| {
            format!(
                r#"{{"id":"{id}","lapTime":{time},"startTime":"{start}","clean":true,
                    "car":{{"id":3,"name":"FIA F4"}},"track":{{"id":{track},"name":"T","variant":""}}}}"#
            )
        };
        let json = format!(
            r#"{{"items":[{}]}}"#,
            [
                lap("cadwell", 42.3, 451, "2026-12-14T20:00:00Z"),
                lap("best", 60.2, 7, "2026-12-19T18:10:00Z"),
                lap("last", 61.0, 7, "2026-12-19T18:40:00Z"),
            ]
            .join(",")
        );
        let laps = newest_first(parse_g61_laps_json(&json).unwrap());
        let ids: Vec<&str> = laps.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["last", "best", "cadwell"]);
    }

    #[test]
    fn a_token_is_accepted_only_when_garage61_says_so() {
        let check = |status: &'static str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/me", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 2048];
                let n = stream.read(&mut request).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                )
                .unwrap();
                String::from_utf8_lossy(&request[..n]).into_owned()
            });
            let result = check_token_at(&url, "abc");
            assert!(server.join().unwrap().contains("Bearer abc"));
            result
        };
        assert!(check("200 OK").is_ok());
        let error = check("401 Unauthorized").unwrap_err();
        assert!(error.contains("rejected that token"), "{error}");
        // ureq's own error would show the header, and with it the token.
        let error = check_token_at("http://127.0.0.1:1/me", "abc\ndef").unwrap_err();
        assert!(!error.contains("abc"), "{error}");
    }
}
