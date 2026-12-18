use std::f64::consts::PI;

use crate::debrief::ibt::types::IrsdkVarType;

struct VarSpec {
    name: &'static str,
    desc: &'static str,
    unit: &'static str,
    var_type: IrsdkVarType,
    size: usize,
}

const VARS: &[VarSpec] = &[
    VarSpec {
        name: "SessionTime",
        desc: "Seconds since session start",
        unit: "s",
        var_type: IrsdkVarType::Double,
        size: 8,
    },
    VarSpec {
        name: "Lap",
        desc: "Laps started count",
        unit: "",
        var_type: IrsdkVarType::Int,
        size: 4,
    },
    VarSpec {
        name: "LapDistPct",
        desc: "Percentage distance around lap",
        unit: "%",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "Speed",
        desc: "GPS vehicle speed",
        unit: "m/s",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "Throttle",
        desc: "0=off throttle to 1=full throttle",
        unit: "%",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "Brake",
        desc: "0=brake released to 1=max pedal force",
        unit: "%",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "SteeringWheelAngle",
        desc: "Steering wheel angle",
        unit: "rad",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "SteeringWheelTorque",
        desc: "Output torque on steering shaft",
        unit: "N*m",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "SteeringWheelMaxForceNm",
        desc: "Value of strength or max force slider in Nm",
        unit: "N*m",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "Gear",
        desc: "-1=reverse 0=neutral 1..n=current gear",
        unit: "",
        var_type: IrsdkVarType::Int,
        size: 4,
    },
    VarSpec {
        name: "RPM",
        desc: "Engine rpm",
        unit: "revs/min",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "OnPitRoad",
        desc: "Is the player car on pit road",
        unit: "",
        var_type: IrsdkVarType::Bool,
        size: 1,
    },
    VarSpec {
        name: "PlayerCarMyIncidentCount",
        desc: "Players own incident count",
        unit: "",
        var_type: IrsdkVarType::Int,
        size: 4,
    },
    VarSpec {
        name: "PlayerTrackSurface",
        desc: "Players car track surface type",
        unit: "",
        var_type: IrsdkVarType::Int,
        size: 4,
    },
    VarSpec {
        name: "FuelLevel",
        desc: "Liters of fuel remaining",
        unit: "l",
        var_type: IrsdkVarType::Float,
        size: 4,
    },
    VarSpec {
        name: "Lat",
        desc: "Latitude in decimal degrees",
        unit: "deg",
        var_type: IrsdkVarType::Double,
        size: 8,
    },
    VarSpec {
        name: "Lon",
        desc: "Longitude in decimal degrees",
        unit: "deg",
        var_type: IrsdkVarType::Double,
        size: 8,
    },
];

struct CornerProfile {
    apex_pct: f64,
    width_pct: f64,
    min_speed_kph: f64,
    steer_dir: f64,
    brake_peak: f64,
    difficulty: f64,
}

const CORNERS: &[CornerProfile] = &[
    CornerProfile {
        apex_pct: 0.055,
        width_pct: 0.032,
        min_speed_kph: 68.0,
        steer_dir: -1.0,
        brake_peak: 0.94,
        difficulty: 1.45,
    },
    CornerProfile {
        apex_pct: 0.175,
        width_pct: 0.028,
        min_speed_kph: 205.0,
        steer_dir: 1.0,
        brake_peak: 0.12,
        difficulty: 0.45,
    },
    CornerProfile {
        apex_pct: 0.345,
        width_pct: 0.038,
        min_speed_kph: 108.0,
        steer_dir: -1.0,
        brake_peak: 0.88,
        difficulty: 1.25,
    },
    CornerProfile {
        apex_pct: 0.465,
        width_pct: 0.036,
        min_speed_kph: 84.0,
        steer_dir: -1.0,
        brake_peak: 0.82,
        difficulty: 1.10,
    },
    CornerProfile {
        apex_pct: 0.605,
        width_pct: 0.035,
        min_speed_kph: 152.0,
        steer_dir: 1.0,
        brake_peak: 0.48,
        difficulty: 1.35,
    },
    CornerProfile {
        apex_pct: 0.725,
        width_pct: 0.032,
        min_speed_kph: 122.0,
        steer_dir: -1.0,
        brake_peak: 0.68,
        difficulty: 0.75,
    },
    CornerProfile {
        apex_pct: 0.860,
        width_pct: 0.024,
        min_speed_kph: 222.0,
        steer_dir: 1.0,
        brake_peak: 0.05,
        difficulty: 0.30,
    },
    CornerProfile {
        apex_pct: 0.945,
        width_pct: 0.034,
        min_speed_kph: 64.0,
        steer_dir: -1.0,
        brake_peak: 0.96,
        difficulty: 1.65,
    },
];

struct Mulberry32(u32);
impl Mulberry32 {
    fn next_f64(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b_79f5);
        let mut t = (self.0 ^ (self.0 >> 15)).wrapping_mul(1 | self.0);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        ((t ^ (t >> 14)) as f64) / 4_294_967_296.0
    }
}

const SPA_GPS_LOOP: &[(f64, f64)] = &[
    (50.444251, 5.965020),
    (50.444818, 5.964510),
    (50.445386, 5.964000),
    (50.445953, 5.963491),
    (50.446103, 5.964050),
    (50.445817, 5.964972),
    (50.445515, 5.965881),
    (50.445143, 5.966724),
    (50.444720, 5.967505),
    (50.444230, 5.968183),
    (50.443729, 5.968843),
    (50.443228, 5.969502),
    (50.442727, 5.970162),
    (50.442318, 5.970951),
    (50.441878, 5.971688),
    (50.441259, 5.971984),
    (50.440642, 5.972281),
    (50.440087, 5.972825),
    (50.439533, 5.973369),
    (50.438979, 5.973914),
    (50.438410, 5.974415),
    (50.437793, 5.974750),
    (50.437164, 5.975033),
    (50.436536, 5.975315),
    (50.435908, 5.975598),
    (50.435279, 5.975882),
    (50.434652, 5.976168),
    (50.434024, 5.976453),
    (50.433396, 5.976738),
    (50.432768, 5.977024),
    (50.432139, 5.977305),
    (50.431506, 5.977555),
    (50.431022, 5.976973),
    (50.430419, 5.976797),
    (50.429781, 5.977021),
    (50.429222, 5.976627),
    (50.428851, 5.975782),
    (50.428479, 5.974938),
    (50.428107, 5.974094),
    (50.427737, 5.973248),
    (50.427873, 5.972349),
    (50.428465, 5.972473),
    (50.428818, 5.973336),
    (50.429183, 5.974182),
    (50.429799, 5.974206),
    (50.430418, 5.973875),
    (50.431044, 5.973582),
    (50.431683, 5.973374),
    (50.432326, 5.973182),
    (50.432969, 5.973003),
    (50.433612, 5.972818),
    (50.434090, 5.972151),
    (50.434211, 5.971152),
    (50.434162, 5.970139),
    (50.433822, 5.969276),
    (50.433265, 5.968754),
    (50.432658, 5.968373),
    (50.432051, 5.967991),
    (50.431444, 5.967609),
    (50.430838, 5.967225),
    (50.430417, 5.966492),
    (50.430541, 5.965525),
    (50.430694, 5.964562),
    (50.430295, 5.963793),
    (50.429744, 5.963242),
    (50.429192, 5.962690),
    (50.428768, 5.961968),
    (50.429030, 5.961066),
    (50.429416, 5.960237),
    (50.429936, 5.959657),
    (50.430574, 5.959742),
    (50.431181, 5.960117),
    (50.431733, 5.960664),
    (50.432221, 5.961346),
    (50.432678, 5.962080),
    (50.433064, 5.962905),
    (50.433372, 5.963810),
    (50.433674, 5.964720),
    (50.433989, 5.965619),
    (50.434414, 5.966394),
    (50.434950, 5.966974),
    (50.435540, 5.967416),
    (50.436136, 5.967836),
    (50.436763, 5.968090),
    (50.437390, 5.967842),
    (50.438000, 5.967472),
    (50.438612, 5.967110),
    (50.439232, 5.966791),
    (50.439875, 5.966613),
    (50.440527, 5.966525),
    (50.441179, 5.966456),
    (50.441541, 5.966953),
    (50.441989, 5.967080),
    (50.442547, 5.966544),
    (50.443115, 5.966036),
    (50.443683, 5.965528),
];

fn track_lat_lon(pct: f64) -> (f64, f64) {
    let p = pct.rem_euclid(1.0) * SPA_GPS_LOOP.len() as f64;
    let i0 = (p.floor() as usize) % SPA_GPS_LOOP.len();
    let i1 = (i0 + 1) % SPA_GPS_LOOP.len();
    let a = p - p.floor();
    let (lat0, lon0) = SPA_GPS_LOOP[i0];
    let (lat1, lon1) = SPA_GPS_LOOP[i1];
    (lat0 + (lat1 - lat0) * a, lon0 + (lon1 - lon0) * a)
}

fn write_ascii(buf: &mut [u8], offset: usize, s: &str, max_len: usize) {
    let bytes = s.as_bytes();
    let len = bytes.len().min(max_len.saturating_sub(1));
    buf[offset..offset + len].copy_from_slice(&bytes[..len]);
    buf[offset + len] = 0;
}

pub fn generate_sample_ibt_bytes(tick_rate: i32) -> Vec<u8> {
    let mut rng = Mulberry32(2026_1215);
    let track_len_m = 7004.0;
    let base_top_kph = 266.0;
    let dt = 1.0 / tick_rate as f64;
    let total_laps = 9;

    struct Row {
        session_time: f64,
        lap: i32,
        dist: f32,
        speed: f32,
        throttle: f32,
        brake: f32,
        steering: f32,
        steer_torque: f32,
        max_ffb: f32,
        gear: i32,
        rpm: f32,
        on_pit: u8,
        incidents: i32,
        surface: i32,
        fuel: f32,
        lat: f64,
        lon: f64,
    }

    let mut rows = Vec::with_capacity((total_laps as usize) * 145 * (tick_rate as usize));
    let mut session_time = 120.0;
    let mut fuel = 52.4;
    let mut incidents = 0i32;

    for lap_num in 1..=total_laps {
        let is_outlap = lap_num == 1;
        let is_inc_lap = lap_num == 6;
        let stint_age = (lap_num - 2).max(0) as f64;
        let wear_kph = stint_age * 0.55;

        let exec: Vec<(f64, f64, f64)> = CORNERS
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                let is_strong = (lap_num == 3 && idx != 7) || (lap_num == 4 && idx == 7);
                let jitter = if is_strong {
                    -0.35
                } else {
                    (rng.next_f64() - 0.25) * c.difficulty
                };
                let brake_shift = jitter * 0.0042;
                let speed_pen =
                    (jitter * 5.4).max(-2.5) + wear_kph + if is_outlap { 8.0 } else { 0.0 };
                let exit_delay = (jitter * 0.0038).max(-0.002);
                (brake_shift, speed_pen, exit_delay)
            })
            .collect();

        let mut dist = if is_outlap { 0.035 } else { 0.0 };
        let mut inc_triggered = false;

        while dist < 1.0 {
            let mut target_kph = base_top_kph - wear_kph * 0.3;
            let mut brake = 0.0f64;
            let mut throttle = 1.0f64;
            let mut steering = 0.0f64;
            let mut surface = 3i32;
            let on_pit = u8::from(is_outlap && dist < 0.085);

            if on_pit != 0 {
                target_kph = 60.0;
                throttle = 0.25;
            } else {
                for (ci, c) in CORNERS.iter().enumerate() {
                    let (b_shift, s_pen, e_delay) = exec[ci];
                    let apex = c.apex_pct;
                    let entry_start = apex - c.width_pct * 1.45 - b_shift;
                    let exit_end = apex + c.width_pct * 1.35 + e_delay;

                    if dist >= entry_start && dist <= exit_end {
                        let corner_min = (c.min_speed_kph - s_pen).max(48.0);
                        if dist < apex {
                            let u = (dist - entry_start) / (apex - entry_start).max(0.002);
                            let eased = 0.5 - 0.5 * (u * PI).cos();
                            target_kph =
                                target_kph.min(base_top_kph - (base_top_kph - corner_min) * eased);
                            let brake_shape = ((u * 1.15).min(1.0) * PI).sin();
                            brake = brake.max(c.brake_peak * brake_shape);
                            throttle = throttle.min((1.0 - brake * 1.6).max(0.0));
                            steering = c.steer_dir * (u * PI * 0.5).sin() * 0.55;
                        } else {
                            let u = (dist - apex) / (exit_end - apex).max(0.002);
                            let eased = 0.5 - 0.5 * (u * PI).cos();
                            target_kph =
                                target_kph.min(corner_min + (base_top_kph - corner_min) * eased);
                            brake = (c.brake_peak * 0.25 * (1.0 - (u * 3.0).min(1.0))).max(0.0);
                            throttle = ((u - 0.08) * 1.35).clamp(0.15, 1.0);
                            steering = c.steer_dir * (u * PI * 0.5).cos() * 0.55;
                        }
                    }
                }
            }

            if is_inc_lap && dist > 0.345 && dist < 0.378 {
                surface = 0;
                target_kph *= 0.72;
                throttle *= 0.45;
                if !inc_triggered {
                    incidents += 1;
                    inc_triggered = true;
                }
            }

            let speed_ms = (target_kph / 3.6).max(12.0);
            let gear = if target_kph < 82.0 {
                1
            } else if target_kph < 118.0 {
                2
            } else if target_kph < 156.0 {
                3
            } else if target_kph < 194.0 {
                4
            } else if target_kph < 232.0 {
                5
            } else {
                6
            };
            let rpm = 4800.0 + ((target_kph % 38.0) / 38.0) * 3200.0;
            let (lat, lon) = track_lat_lon(dist);
            let steer_torque = crate::debrief::ibt::analyzer::estimate_steer_force_nm(
                speed_ms as f32,
                brake as f32,
                throttle as f32,
                steering as f32,
                None,
            );

            rows.push(Row {
                session_time,
                lap: lap_num,
                dist: dist as f32,
                speed: speed_ms as f32,
                throttle: throttle as f32,
                brake: brake as f32,
                steering: steering as f32,
                steer_torque,
                max_ffb: 25.0,
                gear,
                rpm: rpm as f32,
                on_pit,
                incidents,
                surface,
                fuel: fuel as f32,
                lat,
                lon,
            });

            dist += (speed_ms * dt) / track_len_m;
            session_time += dt;
            fuel = (fuel - (0.015 + throttle * 0.025) * dt).max(1.0);
        }
    }

    let session_yaml = "---\nWeekendInfo:\n TrackName: spa gp\n TrackID: 163\n TrackLength: 7.00 km\n TrackDisplayName: Circuit de Spa-Francorchamps\n TrackConfigName: Grand Prix Pits\nSessionInfo:\n Sessions:\n - SessionNum: 0\n   SessionType: Practice\nDriverInfo:\n DriverCarIdx: 0\n Drivers:\n - CarIdx: 0\n   UserName: Sample Driver\n   CarScreenName: Porsche 911 GT3 R (992)\n   CarPath: porsche992gt3r\n   CarID: 169\n...\n";

    let session_info_offset = 144usize;
    let session_info_len = session_yaml.len() + 1;
    let var_header_offset = ((session_info_offset + session_info_len + 15) / 16) * 16;
    let data_offset = ((var_header_offset + VARS.len() * 144 + 15) / 16) * 16;

    let mut var_offsets = Vec::with_capacity(VARS.len());
    let mut pos = 0usize;
    for v in VARS {
        let align = if v.size >= 8 {
            8
        } else if v.size >= 4 {
            4
        } else {
            1
        };
        pos = ((pos + align - 1) / align) * align;
        var_offsets.push(pos);
        pos += v.size;
    }
    let buf_len = ((pos + 7) / 8) * 8;
    let total_size = data_offset + rows.len() * buf_len;
    let mut buf = vec![0u8; total_size];

    let put_i32 =
        |b: &mut [u8], off: usize, v: i32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let put_f32 =
        |b: &mut [u8], off: usize, v: f32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let put_f64 =
        |b: &mut [u8], off: usize, v: f64| b[off..off + 8].copy_from_slice(&v.to_le_bytes());

    // irsdk_header
    put_i32(&mut buf, 0, 2);
    put_i32(&mut buf, 4, 1);
    put_i32(&mut buf, 8, tick_rate);
    put_i32(&mut buf, 12, 1);
    put_i32(&mut buf, 16, session_info_len as i32);
    put_i32(&mut buf, 20, session_info_offset as i32);
    put_i32(&mut buf, 24, VARS.len() as i32);
    put_i32(&mut buf, 28, var_header_offset as i32);
    put_i32(&mut buf, 32, 1);
    put_i32(&mut buf, 36, buf_len as i32);
    put_i32(&mut buf, 52, data_offset as i32);

    // irsdk_diskSubHeader
    put_f64(&mut buf, 120, rows[0].session_time);
    put_f64(&mut buf, 128, rows.last().unwrap().session_time);
    put_i32(&mut buf, 136, total_laps);
    put_i32(&mut buf, 140, rows.len() as i32);

    // YAML
    write_ascii(
        &mut buf,
        session_info_offset,
        session_yaml,
        session_info_len,
    );

    // varHeaders
    for (i, v) in VARS.iter().enumerate() {
        let base = var_header_offset + i * 144;
        put_i32(&mut buf, base, v.var_type as i32);
        put_i32(&mut buf, base + 4, var_offsets[i] as i32);
        put_i32(&mut buf, base + 8, 1);
        buf[base + 12] = 0;
        write_ascii(&mut buf, base + 16, v.name, 32);
        write_ascii(&mut buf, base + 48, v.desc, 64);
        write_ascii(&mut buf, base + 112, v.unit, 32);
    }

    // rows
    for (i, r) in rows.iter().enumerate() {
        let base = data_offset + i * buf_len;
        put_f64(&mut buf, base + var_offsets[0], r.session_time);
        put_i32(&mut buf, base + var_offsets[1], r.lap);
        put_f32(&mut buf, base + var_offsets[2], r.dist);
        put_f32(&mut buf, base + var_offsets[3], r.speed);
        put_f32(&mut buf, base + var_offsets[4], r.throttle);
        put_f32(&mut buf, base + var_offsets[5], r.brake);
        put_f32(&mut buf, base + var_offsets[6], r.steering);
        put_f32(&mut buf, base + var_offsets[7], r.steer_torque);
        put_f32(&mut buf, base + var_offsets[8], r.max_ffb);
        put_i32(&mut buf, base + var_offsets[9], r.gear);
        put_f32(&mut buf, base + var_offsets[10], r.rpm);
        buf[base + var_offsets[11]] = r.on_pit;
        put_i32(&mut buf, base + var_offsets[12], r.incidents);
        put_i32(&mut buf, base + var_offsets[13], r.surface);
        put_f32(&mut buf, base + var_offsets[14], r.fuel);
        put_f64(&mut buf, base + var_offsets[15], r.lat);
        put_f64(&mut buf, base + var_offsets[16], r.lon);
    }

    buf
}
