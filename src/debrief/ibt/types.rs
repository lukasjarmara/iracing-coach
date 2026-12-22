use crate::telemetry::Corner;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum IrsdkVarType {
    Char = 0,
    Bool = 1,
    Int = 2,
    BitField = 3,
    Float = 4,
    Double = 5,
}

impl IrsdkVarType {
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Char),
            1 => Some(Self::Bool),
            2 => Some(Self::Int),
            3 => Some(Self::BitField),
            4 => Some(Self::Float),
            5 => Some(Self::Double),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct IbtHeader {
    pub ver: i32,
    pub status: i32,
    pub tick_rate: i32,
    pub session_info_update: i32,
    pub session_info_len: i32,
    pub session_info_offset: i32,
    pub num_vars: i32,
    pub var_header_offset: i32,
    pub num_buf: i32,
    pub buf_len: i32,
    pub data_offset: i32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct IbtDiskSubHeader {
    pub session_start_date: i64,
    pub session_start_time: f64,
    pub session_end_time: f64,
    pub session_lap_count: i32,
    pub session_record_count: i32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct IbtVarHeader {
    pub var_type: IrsdkVarType,
    pub offset: usize,
    pub count: i32,
    pub count_as_time: bool,
    pub name: String,
    pub desc: String,
    pub unit: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SessionMeta {
    pub track_name: String,
    pub track_config: String,
    pub track_length_meters: f64,
    pub car_name: String,
    pub driver_name: String,
    pub session_type: String,
    pub session_types: Vec<(i32, String)>,
    pub tick_rate: i32,
    pub record_count: usize,
    pub duration_sec: f64,
    pub available_channels: Vec<String>,
    pub missing_optional_channels: Vec<String>,
    pub max_ffb_nm: f32,
    pub steer_force_estimated: bool,
    /// iRacing `(CarID, TrackID)` of the player's car, when the recording has them.
    pub combo: Option<(i32, i32)>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RawTelemetryChannels {
    pub sample_count: usize,
    pub session_time: Vec<f64>,
    pub lap: Vec<i32>,
    pub lap_dist_pct: Vec<f32>,
    pub speed: Vec<f32>,
    pub throttle: Vec<f32>,
    pub brake: Vec<f32>,
    pub steering: Vec<f32>,
    pub gear: Vec<i32>,
    pub rpm: Vec<f32>,
    pub on_pit_road: Vec<u8>,
    pub incident_count: Vec<i32>,
    pub track_surface: Vec<i32>,
    pub fuel_level: Vec<f32>,
    /// Track surface temperature (°C).
    pub track_temp_c: Option<Vec<f32>>,
    /// `SessionNum`: practice / qualify / race inside one recording (0 when absent).
    pub session_num: Vec<i32>,
    /// `PlayerCarTowTime`: seconds of tow remaining, > 0 while being towed / reset to pits.
    pub tow_time: Vec<f32>,
    pub steer_torque_nm: Option<Vec<f32>>,
    /// Force feedback output after iRacing's own scaling, -1 to 1. It stops at ±1 when clipping.
    pub steer_pct_torque_sign: Option<Vec<f32>>,
    /// Per-sample measured `SteeringWheelMaxForceNm` when present in the recording.
    pub max_ffb_nm: Option<Vec<f32>>,
    pub lat_accel: Option<Vec<f32>>,
    pub yaw_rate: Option<Vec<f32>>,
    /// Headwind along the car's heading (m/s): `WindVel · cos(WindDir − YawNorth)`, with
    /// `WindDir` the direction the wind comes from. iRacing measures it at start/finish.
    pub wind_along_ms: Option<Vec<f32>>,
    /// LF, RF, LR, RR wheel speeds (m/s). Some cars' recordings don't have them.
    pub wheel_speeds: Option<Vec<[f32; 4]>>,
    pub abs_active: Option<Vec<bool>>,
    /// Full-course caution. A local yellow on a road course is not one.
    pub caution: Option<Vec<bool>>,
    /// Angle between where the car points and where it is going (degrees).
    pub slide_deg: Option<Vec<f32>>,
    pub lat: Option<Vec<f64>>,
    pub lon: Option<Vec<f64>>,
    /// In-car settings, in the order of `DIALS`. Cars record only the ones they have.
    pub dials: [Option<Vec<f32>>; DIALS.len()],
}

/// iRacing channel, name and unit of the settings a driver changes on track.
pub const DIALS: [(&str, &str, &str); 6] = [
    ("dcBrakeBias", "Brake bias", "%"),
    ("dcTractionControl", "TC", ""),
    ("dcTractionControl2", "TC 2", ""),
    ("dcABS", "ABS", ""),
    ("dcAntiRollFront", "Front ARB", ""),
    ("dcAntiRollRear", "Rear ARB", ""),
];

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ParsedIbt {
    pub header: IbtHeader,
    pub disk_sub_header: IbtDiskSubHeader,
    pub var_headers: Vec<IbtVarHeader>,
    pub session_yaml: String,
    pub meta: SessionMeta,
    pub channels: RawTelemetryChannels,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LapExcludeReason {
    Outlap,
    Inlap,
    Partial,
    Incident,
    Pit,
    Towed,
    Start,
    Slipstream,
    Caution,
}

impl LapExcludeReason {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Outlap => "OUT",
            Self::Inlap => "IN",
            Self::Partial => "DNF",
            Self::Incident => "INC",
            Self::Pit => "PIT",
            Self::Towed => "TOW",
            Self::Start => "START",
            Self::Slipstream => "SLIP",
            Self::Caution => "FCY",
        }
    }
}

/// Lap number of a Garage 61 lap laid over a stint. iRacing's own count starts at 0.
pub const G61_LAP: i32 = -1;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct LapSummary {
    pub lap_number: i32,
    pub lap_time_sec: f64,
    pub delta_to_best_sec: f64,
    pub is_clean: bool,
    pub exclude_reasons: Vec<LapExcludeReason>,
    pub fuel_used_liters: Option<f32>,
    /// Fuel in the car at the start of the lap.
    pub fuel_start_liters: Option<f32>,
    pub track_temp_c: Option<f32>,
    /// Halfway through the lap, in the order of `DIALS`.
    pub dials: [Option<f32>; DIALS.len()],
    pub max_speed_kph: f32,
    pub min_speed_kph: f32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ResampledLap {
    pub lap_number: i32,
    pub bins: usize,
    pub elapsed_time: Vec<f32>,
    pub speed_kph: Vec<f32>,
    pub throttle_pct: Vec<f32>,
    pub brake_pct: Vec<f32>,
    pub steering_deg: Vec<f32>,
    pub steer_force_nm: Vec<f32>,
    pub steer_force_pct: Vec<f32>,
    pub yaw_rate_deg_s: Vec<f32>,
    pub lat_g: Vec<f32>,
    /// Degrees of steering, + oversteer, - understeer. `None` without a steering fit.
    pub balance_deg: Option<Vec<f32>>,
    pub rotation_deg_s2: Vec<f32>,
    pub rpm: Vec<f32>,
    pub gear: Vec<i8>,
    /// Wind along the car's heading (m/s), when the recording has wind and heading.
    pub wind_along_ms: Option<Vec<f32>>,
    /// `None` when the recording has no ABS channel.
    pub abs_active: Option<Vec<bool>>,
    /// Latitude and longitude (degrees).
    pub pos: Option<Vec<[f64; 2]>>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CornerSegment {
    pub id: String,
    pub index: usize,
    pub label: String,
    pub start_pct: f64,
    pub end_pct: f64,
    pub apex_pct: f64,
    pub start_meters: f64,
    pub end_meters: f64,
    /// This and the times and losses below run from the corner's start to the next corner.
    pub best_time_sec: f64,
    /// The fastest lap through here, when that isn't the reference lap.
    pub faster_lap: Option<i32>,
    pub ref_time_sec: f64,
    pub median_loss_sec: f64,
    pub max_loss_sec: f64,
    pub recurrence_rate: f64,
    pub recurrence_count: usize,
    pub clean_lap_count: usize,
    pub brake_point_spread_meters: Option<f64>,
    pub apex_speed_spread_kph: f64,
    pub throttle_pickup_spread_meters: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct TrackPoint2D {
    pub pct: f64,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct StintEnvelope {
    pub bins: usize,
    pub speed_min: Vec<f32>,
    pub speed_max: Vec<f32>,
}

/// Fuel burn over the clean laps.
#[derive(Debug, Clone, Copy)]
pub struct FuelStats {
    pub median_l_per_lap: f64,
    pub max_l_per_lap: f64,
    pub median_lap_sec: f64,
    pub lap_count: usize,
}

impl FuelStats {
    /// Laps in a race of `minutes`, and the fuel for them plus `extra_laps`.
    pub fn race_fuel_liters(&self, minutes: u32, extra_laps: u32) -> (u32, f64) {
        let race_laps = (f64::from(minutes) * 60.0 / self.median_lap_sec).ceil() as u32;
        let fuel = f64::from(race_laps + extra_laps) * self.median_l_per_lap;
        (race_laps, fuel)
    }
}

/// Force feedback while cornering on track.
#[derive(Debug, Clone, Copy)]
pub struct FfbStats {
    /// Share of the samples where the force feedback was at its limit (%).
    pub clip_pct: f64,
    pub p99_torque_nm: f64,
    pub max_ffb_nm: f64,
    /// Only when a higher Max Force would stop the clipping.
    pub suggested_max_force_nm: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct DebriefAnalysis {
    pub meta: SessionMeta,
    pub laps: Vec<LapSummary>,
    pub resampled_laps: BTreeMap<i32, ResampledLap>,
    pub default_ref_lap: Option<i32>,
    pub default_comp_lap: Option<i32>,
    /// What the `G61_LAP` was called when it was picked for the beeps, if that is what it is.
    pub picked_label: Option<String>,
    pub best_clean_lap_sec: Option<f64>,
    pub theoretical_best_sec: Option<f64>,
    pub potential_gain_sec: Option<f64>,
    pub clean_lap_count: usize,
    pub excluded_lap_count: usize,
    pub lap_time_std_dev_sec: Option<f64>,
    pub pace_drift_sec_per_lap: Option<f64>,
    /// The turns every lap is numbered by.
    pub turns: Vec<Corner>,
    pub segments: Vec<CornerSegment>,
    pub track_outline: Option<Vec<TrackPoint2D>>,
    pub envelope: Option<StintEnvelope>,
    pub warnings: Vec<String>,
    /// Big lockups that came with lost time, or why they could not be checked.
    pub lockups: Result<Vec<super::lockups::Lockup>, &'static str>,
    pub steer_fit: Option<super::analyzer::SteerFit>,
    pub fuel: Option<FuelStats>,
    pub ffb: Option<FfbStats>,
}

impl RawTelemetryChannels {
    /// Copy of the samples in `r` (used to analyse one session of a multi-session recording).
    pub fn slice(&self, r: std::ops::Range<usize>) -> Self {
        let v = |x: &Vec<f32>| x[r.clone()].to_vec();
        Self {
            sample_count: r.len(),
            session_time: self.session_time[r.clone()].to_vec(),
            lap: self.lap[r.clone()].to_vec(),
            lap_dist_pct: v(&self.lap_dist_pct),
            speed: v(&self.speed),
            throttle: v(&self.throttle),
            brake: v(&self.brake),
            steering: v(&self.steering),
            gear: self.gear[r.clone()].to_vec(),
            rpm: v(&self.rpm),
            on_pit_road: self.on_pit_road[r.clone()].to_vec(),
            incident_count: self.incident_count[r.clone()].to_vec(),
            track_surface: self.track_surface[r.clone()].to_vec(),
            fuel_level: v(&self.fuel_level),
            track_temp_c: self.track_temp_c.as_ref().map(v),
            session_num: self.session_num[r.clone()].to_vec(),
            tow_time: v(&self.tow_time),
            steer_torque_nm: self.steer_torque_nm.as_ref().map(v),
            steer_pct_torque_sign: self.steer_pct_torque_sign.as_ref().map(v),
            max_ffb_nm: self.max_ffb_nm.as_ref().map(v),
            lat_accel: self.lat_accel.as_ref().map(v),
            yaw_rate: self.yaw_rate.as_ref().map(v),
            wind_along_ms: self.wind_along_ms.as_ref().map(v),
            wheel_speeds: self.wheel_speeds.as_ref().map(|x| x[r.clone()].to_vec()),
            abs_active: self.abs_active.as_ref().map(|x| x[r.clone()].to_vec()),
            caution: self.caution.as_ref().map(|x| x[r.clone()].to_vec()),
            slide_deg: self.slide_deg.as_ref().map(v),
            lat: self.lat.as_ref().map(|x| x[r.clone()].to_vec()),
            lon: self.lon.as_ref().map(|x| x[r.clone()].to_vec()),
            dials: self.dials.each_ref().map(|d| d.as_ref().map(v)),
        }
    }
}
