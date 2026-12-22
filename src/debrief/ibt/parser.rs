use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use memmap2::Mmap;

use crate::debrief::ibt::types::{
    IbtDiskSubHeader, IbtHeader, IbtVarHeader, IrsdkVarType, ParsedIbt, RawTelemetryChannels,
    SessionMeta, DIALS,
};
use crate::telemetry::at_line;

const HEADER_SIZE: usize = 112;
const DISK_SUBHEADER_SIZE: usize = 32;
const VAR_HEADER_SIZE: usize = 144;

const REQUIRED_CHANNELS: &[&str] = &["SessionTime", "Lap", "LapDistPct", "Speed"];
const OPTIONAL_CHANNELS: &[&str] = &[
    "Throttle",
    "Brake",
    "SteeringWheelAngle",
    "SteeringWheelTorque",
    "SteeringWheelMaxForceNm",
    "LatAccel",
    "YawRate",
    "Gear",
    "RPM",
    "OnPitRoad",
    "PlayerCarMyIncidentCount",
    "PlayerTrackSurface",
    "FuelLevel",
    "Lat",
    "Lon",
    "SessionNum",
    "PlayerCarTowTime",
    "WindVel",
    "WindDir",
    "YawNorth",
];

#[inline]
fn read_i32_le(data: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[inline]
fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[inline]
fn read_i64_le(data: &[u8], offset: usize) -> i64 {
    i64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

#[inline]
fn read_f32_le(data: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[inline]
fn read_f64_le(data: &[u8], offset: usize) -> f64 {
    f64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn read_cstr(data: &[u8], offset: usize, max_len: usize) -> String {
    let end_limit = (offset + max_len).min(data.len());
    let slice = &data[offset..end_limit];
    let nul_pos = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    slice[..nul_pos].iter().map(|&b| b as char).collect()
}

#[inline]
fn read_var_f64(row: &[u8], vh: &IbtVarHeader) -> f64 {
    let pos = vh.offset;
    match vh.var_type {
        IrsdkVarType::Char => row[pos] as i8 as f64,
        IrsdkVarType::Bool => {
            if row[pos] != 0 {
                1.0
            } else {
                0.0
            }
        }
        IrsdkVarType::Int => read_i32_le(row, pos) as f64,
        IrsdkVarType::BitField => read_u32_le(row, pos) as f64,
        IrsdkVarType::Float => read_f32_le(row, pos) as f64,
        IrsdkVarType::Double => read_f64_le(row, pos),
    }
}

fn extract_yaml_field(yaml: &str, key: &str) -> Option<String> {
    let needle = format!("{}:", key);
    for line in yaml.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix(&needle) {
            let val = rest.trim().trim_matches(|c| c == '\'' || c == '"').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// `SessionInfo: Sessions:` list → (SessionNum, SessionType), e.g. (0, Practice), (1, Qualify), (2, Race).
pub fn extract_session_types(yaml: &str) -> Vec<(i32, String)> {
    let Some((_, rest)) = yaml.split_once("SessionInfo:") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut current: Option<i32> = None;
    for line in rest.lines() {
        if !line.is_empty() && !line.starts_with(' ') && !line.starts_with('-') {
            break; // next top-level YAML section
        }
        let t = line.trim_start().trim_start_matches("- ").trim();
        if let Some(v) = t.strip_prefix("SessionNum:") {
            current = v.trim().parse().ok();
        } else if let (Some(v), Some(n)) = (t.strip_prefix("SessionType:"), current) {
            if !out.iter().any(|(m, _)| *m == n) {
                out.push((n, v.trim().trim_matches('\'').to_string()));
            }
        }
    }
    out
}

fn parse_track_length_meters(raw: Option<String>) -> f64 {
    let Some(s) = raw else { return 5000.0 };
    let lower = s.to_ascii_lowercase();
    let num: f64 = lower
        .split_whitespace()
        .next()
        .and_then(|tok| tok.parse::<f64>().ok())
        .unwrap_or(5.0);
    if lower.contains("km") {
        (num * 1000.0).round()
    } else if lower.contains("mi") {
        (num * 1609.344).round()
    } else if lower.contains('m') {
        num.round()
    } else {
        5000.0
    }
}

/// The track and car of an `.ibt` file, from its header alone. `None` without a full lap.
pub fn track_and_car(path: &Path) -> Option<(String, String)> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; HEADER_SIZE + DISK_SUBHEADER_SIZE];
    file.read_exact(&mut head).ok()?;
    // One is the lap out of the pits. iRacing fills this in when the recording ends.
    if read_i32_le(&head, 136) < 2 {
        return None;
    }
    let len = usize::try_from(read_i32_le(&head, 16)).ok()?;
    let offset = u64::try_from(read_i32_le(&head, 20)).ok()?;
    if len > 16 << 20 {
        return None;
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut yaml = vec![0u8; len];
    file.read_exact(&mut yaml).ok()?;
    let info = crate::irsdk::SessionInfo::parse(&crate::irsdk::decode_session_yaml(&yaml));
    let known = !info.track_display_name.is_empty() && !info.car_screen_name.is_empty();
    known.then_some((info.track_display_name, info.car_screen_name))
}

/// Memory-maps an `.ibt` file directly from disk (zero full-file copy into RAM) and parses it.
pub fn parse_ibt_file(path: &Path) -> Result<(ParsedIbt, u64), String> {
    let file = File::open(path).map_err(|e| format!("Failed to open {}: {}", path.display(), e))?;
    let byte_len = file
        .metadata()
        .map_err(|e| format!("Failed to read metadata: {}", e))?
        .len();
    // SAFETY: File is opened read-only and we only read immutable slices from the mapping.
    let mmap = unsafe {
        Mmap::map(&file).map_err(|e| format!("Failed to memory-map {}: {}", path.display(), e))?
    };
    let parsed = parse_ibt_bytes(&mmap)?;
    Ok((parsed, byte_len))
}

pub fn parse_ibt_bytes(data: &[u8]) -> Result<ParsedIbt, String> {
    if data.len() < HEADER_SIZE + DISK_SUBHEADER_SIZE {
        return Err(format!(
            "File is too small ({} bytes) to be a valid iRacing .ibt recording.",
            data.len()
        ));
    }

    let ver = read_i32_le(data, 0);
    let status = read_i32_le(data, 4);
    let tick_rate = read_i32_le(data, 8);
    let session_info_update = read_i32_le(data, 12);
    let session_info_len = read_i32_le(data, 16);
    let session_info_offset = read_i32_le(data, 20);
    let num_vars = read_i32_le(data, 24);
    let var_header_offset = read_i32_le(data, 28);
    let num_buf = read_i32_le(data, 32);
    let buf_len = read_i32_le(data, 36);
    let data_offset = read_i32_le(data, 52);

    if !(1..=10).contains(&ver) || tick_rate <= 0 || tick_rate > 1000 {
        return Err(format!(
            "Invalid .ibt header (version={}, tick_rate={}). Confirm this is an uncompressed iRacing .ibt file.",
            ver, tick_rate
        ));
    }
    if num_vars <= 0 || buf_len <= 0 || data_offset <= 0 || (data_offset as usize) >= data.len() {
        return Err(format!(
            "Corrupt .ibt layout (num_vars={}, buf_len={}, data_offset={}).",
            num_vars, buf_len, data_offset
        ));
    }

    let header = IbtHeader {
        ver,
        status,
        tick_rate,
        session_info_update,
        session_info_len,
        session_info_offset,
        num_vars,
        var_header_offset,
        num_buf,
        buf_len,
        data_offset,
    };

    let session_start_date = read_i64_le(data, 112);
    let session_start_time = read_f64_le(data, 120);
    let session_end_time = read_f64_le(data, 128);
    let session_lap_count = read_i32_le(data, 136);
    let declared_records = read_i32_le(data, 140);

    let data_off = data_offset as usize;
    let row_len = buf_len as usize;
    let available_records = (data.len() - data_off) / row_len;
    let record_count = if declared_records > 0 && (declared_records as usize) <= available_records {
        declared_records as usize
    } else {
        available_records
    };

    if record_count == 0 {
        return Err("This .ibt file contains 0 telemetry samples.".to_string());
    }

    let disk_sub_header = IbtDiskSubHeader {
        session_start_date,
        session_start_time,
        session_end_time,
        session_lap_count,
        session_record_count: record_count as i32,
    };

    let session_yaml = if session_info_offset > 0
        && session_info_len > 0
        && (session_info_offset as usize) + (session_info_len as usize) <= data.len()
    {
        let start = session_info_offset as usize;
        crate::irsdk::decode_session_yaml(&data[start..start + session_info_len as usize])
    } else {
        String::new()
    };

    let vh_off = var_header_offset as usize;
    let num_v = num_vars as usize;
    if vh_off + num_v * VAR_HEADER_SIZE > data.len() {
        return Err("Variable header table extends past end of file.".to_string());
    }

    let mut var_headers = Vec::with_capacity(num_v);
    let mut var_map: HashMap<String, usize> = HashMap::with_capacity(num_v);

    for i in 0..num_v {
        let base = vh_off + i * VAR_HEADER_SIZE;
        let var_type = IrsdkVarType::from_i32(read_i32_le(data, base))
            .ok_or_else(|| format!("Unsupported var type at header {}", i))?;
        let offset = read_i32_le(data, base + 4) as usize;
        let count = read_i32_le(data, base + 8);
        let count_as_time = data[base + 12] != 0;
        let name = read_cstr(data, base + 16, 32);
        let desc = read_cstr(data, base + 48, 64);
        let unit = read_cstr(data, base + 112, 32);

        var_map.insert(name.clone(), i);
        var_headers.push(IbtVarHeader {
            var_type,
            offset,
            count,
            count_as_time,
            name,
            desc,
            unit,
        });
    }

    let missing_req: Vec<&str> = REQUIRED_CHANNELS
        .iter()
        .copied()
        .filter(|name| !var_map.contains_key(*name))
        .collect();
    if !missing_req.is_empty() {
        return Err(format!(
            "Missing required telemetry channels: {}.",
            missing_req.join(", ")
        ));
    }

    let missing_optional_channels: Vec<String> = OPTIONAL_CHANNELS
        .iter()
        .copied()
        .filter(|name| !var_map.contains_key(*name))
        .map(String::from)
        .collect();

    let get_vh = |name: &str| var_map.get(name).map(|&idx| &var_headers[idx]);

    let vh_time = get_vh("SessionTime").unwrap();
    let vh_lap = get_vh("Lap").unwrap();
    let vh_dist = get_vh("LapDistPct").unwrap();
    let vh_speed = get_vh("Speed").unwrap();
    let vh_throttle = get_vh("Throttle");
    let vh_brake = get_vh("Brake");
    let vh_steering = get_vh("SteeringWheelAngle");
    let vh_steer_torque = get_vh("SteeringWheelTorque");
    let vh_steer_pct = get_vh("SteeringWheelPctTorqueSign");
    let vh_max_ffb = get_vh("SteeringWheelMaxForceNm");
    let vh_lat_accel = get_vh("LatAccel");
    let vh_yaw_rate = get_vh("YawRate");
    let vh_gear = get_vh("Gear");
    let vh_rpm = get_vh("RPM");
    let vh_pit = get_vh("OnPitRoad");
    let vh_inc = get_vh("PlayerCarMyIncidentCount");
    let vh_surface = get_vh("PlayerTrackSurface");
    let vh_fuel = get_vh("FuelLevel");
    let vh_track_temp = get_vh("TrackTempCrew").or(get_vh("TrackTemp"));
    let vh_lat = get_vh("Lat");
    let vh_lon = get_vh("Lon");
    let vh_session_num = get_vh("SessionNum");
    let vh_tow = get_vh("PlayerCarTowTime");
    let vh_wind = match (get_vh("WindVel"), get_vh("WindDir"), get_vh("YawNorth")) {
        (Some(v), Some(d), Some(y)) => Some((v, d, y)),
        _ => None,
    };

    let vh_wheels = match ["LFspeed", "RFspeed", "LRspeed", "RRspeed"].map(get_vh) {
        [Some(a), Some(b), Some(c), Some(d)] => Some([a, b, c, d]),
        _ => None,
    };
    let vh_abs = get_vh("BrakeABSactive");
    let vh_dials = DIALS.map(|(channel, ..)| get_vh(channel));
    let vh_flags = get_vh("SessionFlags");
    let vh_velocity = get_vh("VelocityX").zip(get_vh("VelocityY"));

    let mut session_time = Vec::with_capacity(record_count);
    let mut lap = Vec::with_capacity(record_count);
    let mut lap_dist_pct = Vec::with_capacity(record_count);
    let mut speed = Vec::with_capacity(record_count);
    let mut throttle = Vec::with_capacity(record_count);
    let mut brake = Vec::with_capacity(record_count);
    let mut steering = Vec::with_capacity(record_count);
    let mut gear = Vec::with_capacity(record_count);
    let mut rpm = Vec::with_capacity(record_count);
    let mut on_pit_road = Vec::with_capacity(record_count);
    let mut incident_count = Vec::with_capacity(record_count);
    let mut track_surface = Vec::with_capacity(record_count);
    let mut fuel_level = Vec::with_capacity(record_count);
    let mut track_temp_c = vh_track_temp.map(|_| Vec::with_capacity(record_count));
    let mut session_num = Vec::with_capacity(record_count);
    let mut tow_time = Vec::with_capacity(record_count);
    let mut steer_torque_nm = vh_steer_torque.map(|_| Vec::with_capacity(record_count));
    let mut steer_pct_torque_sign = vh_steer_pct.map(|_| Vec::with_capacity(record_count));
    let mut max_ffb_samples = vh_max_ffb.map(|_| Vec::with_capacity(record_count));
    let mut lat_accel = vh_lat_accel.map(|_| Vec::with_capacity(record_count));
    let mut yaw_rate = vh_yaw_rate.map(|_| Vec::with_capacity(record_count));
    let mut wind_along_ms = vh_wind.map(|_| Vec::with_capacity(record_count));
    let mut wheel_speeds = vh_wheels.map(|_| Vec::with_capacity(record_count));
    let mut dials = vh_dials.map(|v| v.map(|_| Vec::with_capacity(record_count)));
    let mut caution = vh_flags.map(|_| Vec::with_capacity(record_count));
    let mut abs_active = vh_abs.map(|_| Vec::with_capacity(record_count));
    let mut slide_deg = vh_velocity.map(|_| Vec::with_capacity(record_count));
    let mut max_ffb_nm = 0.0f32;

    let has_gps = vh_lat.is_some() && vh_lon.is_some();
    let mut lat = if has_gps {
        Some(Vec::with_capacity(record_count))
    } else {
        None
    };
    let mut lon = if has_gps {
        Some(Vec::with_capacity(record_count))
    } else {
        None
    };

    for i in 0..record_count {
        let row_start = data_off + i * row_len;
        let row = &data[row_start..row_start + row_len];

        session_time.push(read_var_f64(row, vh_time));
        lap.push(read_var_f64(row, vh_lap) as i32);
        lap_dist_pct.push(at_line(read_var_f64(row, vh_dist)) as f32);
        speed.push(read_var_f64(row, vh_speed) as f32);

        throttle.push(vh_throttle.map_or(0.0, |v| read_var_f64(row, v) as f32));
        brake.push(vh_brake.map_or(0.0, |v| read_var_f64(row, v) as f32));
        steering.push(vh_steering.map_or(0.0, |v| read_var_f64(row, v) as f32));
        gear.push(vh_gear.map_or(0, |v| read_var_f64(row, v) as i32));
        rpm.push(vh_rpm.map_or(0.0, |v| read_var_f64(row, v) as f32));
        on_pit_road.push(vh_pit.map_or(0, |v| u8::from(read_var_f64(row, v) != 0.0)));
        incident_count.push(vh_inc.map_or(0, |v| read_var_f64(row, v) as i32));
        track_surface.push(vh_surface.map_or(3, |v| read_var_f64(row, v) as i32));
        if let (Some(out), Some(v)) = (track_temp_c.as_mut(), vh_track_temp) {
            out.push(read_var_f64(row, v) as f32);
        }
        fuel_level.push(vh_fuel.map_or(0.0, |v| read_var_f64(row, v) as f32));
        session_num.push(vh_session_num.map_or(0, |v| read_var_f64(row, v) as i32));
        tow_time.push(vh_tow.map_or(0.0, |v| read_var_f64(row, v) as f32));
        if let (Some(out), Some((v, d, y))) = (wind_along_ms.as_mut(), vh_wind) {
            let along = read_var_f64(row, v) * (read_var_f64(row, d) - read_var_f64(row, y)).cos();
            out.push(along as f32);
        }

        if let (Some(out), Some(vhs)) = (wheel_speeds.as_mut(), vh_wheels) {
            out.push(vhs.map(|v| read_var_f64(row, v) as f32));
        }
        for (out, vh) in dials.iter_mut().zip(vh_dials) {
            if let (Some(out), Some(v)) = (out, vh) {
                out.push(read_var_f64(row, v) as f32);
            }
        }
        if let (Some(out), Some(v)) = (abs_active.as_mut(), vh_abs) {
            out.push(read_var_f64(row, v) != 0.0);
        }
        if let (Some(out), Some(v)) = (caution.as_mut(), vh_flags) {
            // irsdk_caution | irsdk_cautionWaving
            out.push(read_var_f64(row, v) as i64 & 0xC000 != 0);
        }
        if let (Some(out), Some((x, y))) = (slide_deg.as_mut(), vh_velocity) {
            let angle = read_var_f64(row, y).atan2(read_var_f64(row, x));
            out.push(angle.to_degrees() as f32);
        }

        if let (Some(st_v), Some(vh_st)) = (steer_torque_nm.as_mut(), vh_steer_torque) {
            st_v.push(read_var_f64(row, vh_st) as f32);
        }
        if let (Some(out), Some(v)) = (steer_pct_torque_sign.as_mut(), vh_steer_pct) {
            out.push(read_var_f64(row, v) as f32);
        }
        if let (Some(out), Some(vh_mf)) = (max_ffb_samples.as_mut(), vh_max_ffb) {
            let mf = read_var_f64(row, vh_mf) as f32;
            out.push(mf);
            if mf > max_ffb_nm && mf < 100.0 {
                max_ffb_nm = mf;
            }
        }
        if let (Some(la_v), Some(vh_la)) = (lat_accel.as_mut(), vh_lat_accel) {
            la_v.push(read_var_f64(row, vh_la) as f32);
        }
        if let (Some(yr_v), Some(vh_yr)) = (yaw_rate.as_mut(), vh_yaw_rate) {
            yr_v.push(read_var_f64(row, vh_yr) as f32);
        }

        if let (Some(lat_v), Some(lon_v), Some(vla), Some(vlo)) =
            (lat.as_mut(), lon.as_mut(), vh_lat, vh_lon)
        {
            lat_v.push(read_var_f64(row, vla));
            lon_v.push(read_var_f64(row, vlo));
        }
    }

    let track_name = extract_yaml_field(&session_yaml, "TrackDisplayName")
        .or_else(|| extract_yaml_field(&session_yaml, "TrackName"))
        .unwrap_or_else(|| "Unknown track".to_string());
    let track_config = extract_yaml_field(&session_yaml, "TrackConfigName").unwrap_or_default();
    let track_length_meters =
        parse_track_length_meters(extract_yaml_field(&session_yaml, "TrackLength"));
    let player = crate::irsdk::SessionInfo::parse(&session_yaml);
    let combo = player.combo();
    let or = |v: String, unknown: &str| if v.is_empty() { unknown.to_string() } else { v };
    let car_name = or(player.car_screen_name, "Unknown car");
    let driver_name = or(player.user_name, "Driver");
    let session_types = extract_session_types(&session_yaml);
    let last_num = session_num.last().copied().unwrap_or(0);
    let session_type = session_types
        .iter()
        .find(|(n, _)| *n == last_num)
        .map(|(_, t)| t.clone())
        .or_else(|| extract_yaml_field(&session_yaml, "SessionType"))
        .unwrap_or_else(|| "Practice".to_string());
    let duration_sec = if record_count > 1 {
        (session_time[record_count - 1] - session_time[0]).max(0.0)
    } else {
        0.0
    };

    let steer_force_estimated = steer_torque_nm.is_none();
    if max_ffb_nm < 1.0 {
        if let Some(ref st) = steer_torque_nm {
            let peak = st.iter().map(|v| v.abs()).fold(0.0f32, f32::max);
            max_ffb_nm = (peak * 1.05).max(18.0);
        } else {
            max_ffb_nm = 25.0;
        }
    }

    let meta = SessionMeta {
        track_name,
        track_config,
        track_length_meters,
        car_name,
        driver_name,
        session_type,
        session_types,
        tick_rate,
        record_count,
        duration_sec,
        available_channels: var_headers.iter().map(|v| v.name.clone()).collect(),
        missing_optional_channels,
        max_ffb_nm,
        steer_force_estimated,
        combo,
    };

    let channels = RawTelemetryChannels {
        sample_count: record_count,
        session_time,
        lap,
        lap_dist_pct,
        speed,
        throttle,
        brake,
        steering,
        gear,
        rpm,
        on_pit_road,
        incident_count,
        track_surface,
        fuel_level,
        track_temp_c,
        session_num,
        tow_time,
        steer_torque_nm,
        steer_pct_torque_sign,
        max_ffb_nm: max_ffb_samples,
        lat_accel,
        yaw_rate,
        wind_along_ms,
        wheel_speeds,
        abs_active,
        caution,
        slide_deg,
        lat,
        lon,
        dials,
    };

    Ok(ParsedIbt {
        header,
        disk_sub_header,
        var_headers,
        session_yaml,
        meta,
        channels,
    })
}
