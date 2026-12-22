//! iRacing 60 Hz shared-memory telemetry reader.
//!
//! The binary layout parsing (`Header`, `VarHeader`, `VarMap`, `SessionInfo`) is pure
//! and platform independent so it can be unit-tested anywhere. Only the tiny
//! `platform::IrsdkConnection` touches Win32 (`OpenFileMappingW` / `MapViewOfFile`).

use crate::telemetry::at_line;
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const MEM_MAP_NAME: &str = "Local\\IRSDKMemMapFileName";
pub const DATA_VALID_EVENT_NAME: &str = "Local\\IRSDKDataValidEvent";

/// `sizeof(irsdk_header)`: 10 ints + 2 pad ints + 4 * irsdk_varBuf(16 bytes).
pub const HEADER_SIZE: usize = 112;
/// `sizeof(irsdk_varHeader)`: 4 ints/bool+pad (16) + name[32] + desc[64] + unit[32].
pub const VAR_HEADER_SIZE: usize = 144;
pub const MAX_BUFS: usize = 4;
pub const MAX_STRING: usize = 32;
pub const MAX_DESC: usize = 64;
/// `irsdk_stConnected` status bit.
pub const STATUS_CONNECTED: i32 = 1;

const VAR_BUF_BASE: usize = 48;
const VAR_BUF_STRIDE: usize = 16;

fn rd_i32(b: &[u8], off: usize) -> i32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[off..off + 4]);
    i32::from_le_bytes(a)
}

fn cstr_bytes(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    &bytes[..end]
}

/// Decode a NUL-terminated string using the SDK's legacy Latin-1 encoding.
pub fn decode_cstr(b: &[u8]) -> String {
    cstr_bytes(b).iter().copied().map(char::from).collect()
}

pub(crate) fn decode_session_yaml(bytes: &[u8]) -> String {
    let yaml = cstr_bytes(bytes);
    let utf8_declared = yaml.split(|&byte| byte == b'\n').any(|line| {
        let line = std::str::from_utf8(line).unwrap_or_default().trim_start();
        let Some(value) = line.strip_prefix("Encoding:") else {
            return false;
        };
        let encoding = unquote(strip_comment(value.trim_start()));
        encoding.eq_ignore_ascii_case("UTF8") || encoding.eq_ignore_ascii_case("UTF-8")
    });
    if utf8_declared {
        String::from_utf8_lossy(yaml).into_owned()
    } else {
        decode_cstr(yaml)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarType {
    Char,
    Bool,
    Int,
    BitField,
    Float,
    Double,
}

impl VarType {
    pub fn from_i32(v: i32) -> Option<Self> {
        Some(match v {
            0 => VarType::Char,
            1 => VarType::Bool,
            2 => VarType::Int,
            3 => VarType::BitField,
            4 => VarType::Float,
            5 => VarType::Double,
            _ => return None,
        })
    }

    pub fn size(self) -> usize {
        match self {
            VarType::Char | VarType::Bool => 1,
            VarType::Int | VarType::BitField | VarType::Float => 4,
            VarType::Double => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VarBuf {
    pub tick_count: i32,
    pub buf_offset: i32,
}

/// Mirror of `irsdk_header`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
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
    pub var_buf: [VarBuf; MAX_BUFS],
}

impl Header {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < HEADER_SIZE {
            bail!("irsdk header too short: {} bytes", b.len());
        }
        let mut var_buf = [VarBuf::default(); MAX_BUFS];
        for (i, vb) in var_buf.iter_mut().enumerate() {
            let base = VAR_BUF_BASE + i * VAR_BUF_STRIDE;
            vb.tick_count = rd_i32(b, base);
            vb.buf_offset = rd_i32(b, base + 4);
        }
        Ok(Header {
            ver: rd_i32(b, 0),
            status: rd_i32(b, 4),
            tick_rate: rd_i32(b, 8),
            session_info_update: rd_i32(b, 12),
            session_info_len: rd_i32(b, 16),
            session_info_offset: rd_i32(b, 20),
            num_vars: rd_i32(b, 24),
            var_header_offset: rd_i32(b, 28),
            num_buf: rd_i32(b, 32),
            buf_len: rd_i32(b, 36),
            var_buf,
        })
    }

    pub fn is_connected(&self) -> bool {
        self.status & STATUS_CONNECTED != 0
    }

    /// Index + descriptor of the most recently written telemetry buffer (max `tickCount`).
    pub fn latest_buf(&self) -> Option<(usize, VarBuf)> {
        let n = (self.num_buf.max(0) as usize).min(MAX_BUFS);
        self.var_buf[..n]
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, vb)| vb.buf_offset > 0 && vb.tick_count >= 0)
            .max_by_key(|(_, vb)| vb.tick_count)
    }

    /// Sanity-check every size/offset against the mapping length (checked arithmetic) so a
    /// half-initialized or foreign mapping can never cause an out-of-range read.
    pub fn validate(&self, map_len: usize) -> Result<()> {
        if self.ver < 2 {
            bail!("unsupported irsdk header version {}", self.ver);
        }
        let in_range = |off: i32, len: usize| -> bool {
            off > 0
                && len > 0
                && (off as usize)
                    .checked_add(len)
                    .is_some_and(|end| end <= map_len)
        };
        if self.num_vars <= 0 || self.num_vars > 100_000 {
            bail!("invalid irsdk numVars {}", self.num_vars);
        }
        let var_block = (self.num_vars as usize)
            .checked_mul(VAR_HEADER_SIZE)
            .ok_or_else(|| anyhow::anyhow!("irsdk var table size overflow"))?;
        if !in_range(self.var_header_offset, var_block) {
            bail!("irsdk var header table out of range");
        }
        if self.session_info_len <= 0
            || !in_range(self.session_info_offset, self.session_info_len as usize)
        {
            bail!("irsdk session info out of range");
        }
        if self.num_buf <= 0 || self.num_buf as usize > MAX_BUFS {
            bail!("invalid irsdk numBuf {}", self.num_buf);
        }
        if self.buf_len <= 0 {
            bail!("invalid irsdk bufLen {}", self.buf_len);
        }
        for vb in &self.var_buf[..self.num_buf as usize] {
            if !in_range(vb.buf_offset, self.buf_len as usize) {
                bail!("irsdk telemetry buffer out of range");
            }
        }
        Ok(())
    }

    /// Byte offset (within the header) of `varBuf[i].tickCount`, used to re-validate a copy.
    pub fn tick_count_offset(buf_index: usize) -> usize {
        VAR_BUF_BASE + buf_index * VAR_BUF_STRIDE
    }
}

/// Mirror of `irsdk_varHeader` (144 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarHeader {
    pub ty: VarType,
    pub offset: usize,
    pub count: usize,
    pub count_as_time: bool,
    pub name: String,
    pub desc: String,
    pub unit: String,
}

impl VarHeader {
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < VAR_HEADER_SIZE {
            bail!("irsdk var header too short: {} bytes", b.len());
        }
        let raw_ty = rd_i32(b, 0);
        let Some(ty) = VarType::from_i32(raw_ty) else {
            bail!("unknown irsdk var type {raw_ty}");
        };
        let offset = rd_i32(b, 4);
        let count = rd_i32(b, 8);
        if offset < 0 || count < 0 {
            bail!("negative var offset/count");
        }
        Ok(VarHeader {
            ty,
            offset: offset as usize,
            count: count as usize,
            count_as_time: b[12] != 0,
            // b[13..16] = pad[3]
            name: decode_cstr(&b[16..16 + MAX_STRING]),
            desc: decode_cstr(&b[48..48 + MAX_DESC]),
            unit: decode_cstr(&b[112..112 + MAX_STRING]),
        })
    }

    /// Read element 0 of this variable from a telemetry buffer as `f64`.
    pub fn read_f64(&self, buf: &[u8]) -> Option<f64> {
        let end = self.offset.checked_add(self.ty.size())?;
        let s = buf.get(self.offset..end)?;
        Some(match self.ty {
            VarType::Char => s[0] as f64,
            VarType::Bool => {
                if s[0] != 0 {
                    1.0
                } else {
                    0.0
                }
            }
            VarType::Int | VarType::BitField => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f64,
            VarType::Float => f32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f64,
            VarType::Double => {
                let mut a = [0u8; 8];
                a.copy_from_slice(s);
                f64::from_le_bytes(a)
            }
        })
    }
}

/// Name -> descriptor map of every telemetry channel.
#[derive(Debug, Clone, Default)]
pub struct VarMap {
    vars: HashMap<String, VarHeader>,
}

impl VarMap {
    pub fn parse(bytes: &[u8], num_vars: usize) -> Result<Self> {
        let Some(need) = num_vars.checked_mul(VAR_HEADER_SIZE) else {
            bail!("var header block size overflow");
        };
        if bytes.len() < need {
            bail!("var header block too short: {} < {need}", bytes.len());
        }
        let mut vars = HashMap::with_capacity(num_vars);
        let (chunks, _) = bytes[..need].as_chunks::<VAR_HEADER_SIZE>();
        for chunk in chunks {
            // Skip individual malformed entries rather than failing the whole connection.
            if let Ok(vh) = VarHeader::parse(chunk) {
                vars.insert(vh.name.clone(), vh);
            }
        }
        Ok(VarMap { vars })
    }

    pub fn len(&self) -> usize {
        self.vars.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&VarHeader> {
        self.vars.get(name)
    }

    pub fn f64(&self, buf: &[u8], name: &str) -> Option<f64> {
        self.vars.get(name)?.read_f64(buf)
    }

    pub fn f32(&self, buf: &[u8], name: &str) -> Option<f32> {
        self.f64(buf, name).map(|v| v as f32)
    }

    pub fn i32(&self, buf: &[u8], name: &str) -> Option<i32> {
        self.f64(buf, name).map(|v| v as i32)
    }

    pub fn bool(&self, buf: &[u8], name: &str) -> Option<bool> {
        self.f64(buf, name).map(|v| v != 0.0)
    }
}

/// One 60 Hz telemetry frame with the channels the coach needs.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LiveSample {
    pub session_time: f64,
    pub lap_dist_pct: f32,
    /// m/s
    pub speed: f32,
    /// 0..1
    pub brake: f32,
    /// 0..1
    pub throttle: f32,
    /// radians
    pub steering_wheel_angle: f32,
    pub gear: i32,
    /// m/s^2
    pub lat_accel: f32,
    pub lap: i32,
    /// irsdk_CarLeftRight: 0 off, 1 clear, 2+ car(s) alongside. `None` = channel missing.
    pub car_left_right: Option<i32>,
    /// iRacing `IsOnTrack`: the player's car is on track (not in the garage / spectating).
    pub is_on_track: bool,
    pub on_pit_road: bool,
    pub abs_active: bool,
    pub incidents: i32,
    /// iRacing declared the track wet (rain tires allowed).
    pub wet: bool,
    /// Nobody races: full-course yellow, pace lap or cool-down.
    pub neutralized: bool,
}

/// `SessionFlags`: caution | cautionWaving. A local yellow has other bits.
const FULL_COURSE_YELLOW: i32 = 0xC000;
/// `SessionState`: warm-up, parade laps and cool-down. The checkered state (5) is not here: it
/// starts with the leader's finish, while the driver may still be on their last lap.
const NOT_RACING: [i32; 3] = [2, 3, 6];

impl LiveSample {
    pub fn from_buffer(vars: &VarMap, buf: &[u8]) -> Self {
        LiveSample {
            session_time: vars.f64(buf, "SessionTime").unwrap_or(0.0),
            lap_dist_pct: at_line(vars.f32(buf, "LapDistPct").unwrap_or(0.0).into()) as f32,
            speed: vars.f32(buf, "Speed").unwrap_or(0.0),
            brake: vars.f32(buf, "Brake").unwrap_or(0.0),
            throttle: vars.f32(buf, "Throttle").unwrap_or(0.0),
            steering_wheel_angle: vars.f32(buf, "SteeringWheelAngle").unwrap_or(0.0),
            gear: vars.i32(buf, "Gear").unwrap_or(0),
            lat_accel: vars.f32(buf, "LatAccel").unwrap_or(0.0),
            lap: vars.i32(buf, "Lap").unwrap_or(0),
            car_left_right: vars.i32(buf, "CarLeftRight"),
            is_on_track: vars.bool(buf, "IsOnTrack").unwrap_or(false),
            on_pit_road: vars.bool(buf, "OnPitRoad").unwrap_or(false),
            abs_active: vars.bool(buf, "BrakeABSactive").unwrap_or(false),
            incidents: vars.i32(buf, "PlayerCarMyIncidentCount").unwrap_or(0),
            wet: vars.bool(buf, "WeatherDeclaredWet").unwrap_or(false),
            neutralized: vars
                .i32(buf, "SessionFlags")
                .is_some_and(|f| f & FULL_COURSE_YELLOW != 0)
                || vars
                    .i32(buf, "SessionState")
                    .is_some_and(|s| NOT_RACING.contains(&s)),
        }
    }
}

/// The session-info YAML fields we need, extracted structurally (see `SessionInfo::parse`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionInfo {
    pub track_display_name: String,
    pub track_length_m: f32,
    /// iRacing `WeekendInfo.TrackID` (unique per track *layout*).
    pub track_id: Option<i32>,
    pub driver_car_idx: i32,
    pub car_screen_name: String,
    /// The car's folder in iRacing's `setups` (`CarPath`).
    pub car_path: String,
    /// The player's name.
    pub user_name: String,
    /// iRacing `CarID` of the player's car (`DriverInfo.Drivers[CarIdx == DriverCarIdx]`).
    pub car_id: Option<i32>,
}

impl SessionInfo {
    /// Exact `(car_id, track_id)` identity of the current combo, when both are known.
    pub fn combo(&self) -> Option<(i32, i32)> {
        Some((self.car_id?, self.track_id?))
    }
}

/// Strip a comment from a YAML scalar. Quotes in plain scalars are literal.
fn strip_comment(s: &str) -> &str {
    let mut chars = s.char_indices().peekable();
    let mut quote = chars
        .next_if(|(_, c)| matches!(c, '"' | '\''))
        .map(|(_, c)| c);
    let mut prev_ws = true;
    while let Some((i, c)) = chars.next() {
        match quote {
            Some('"') if c == '\\' => {
                chars.next();
            }
            Some('\'') if c == '\'' && chars.next_if(|(_, next)| *next == '\'').is_some() => {}
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '#' && prev_ws => return &s[..i],
            None => {}
        }
        prev_ws = c.is_whitespace();
    }
    s
}

/// Unquote a YAML scalar: `"a \"b\""` / `'it''s'` / plain.
fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(o) => out.push(o),
                    None => {}
                }
            } else {
                out.push(c);
            }
        }
        out
    } else if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
        v[1..v.len() - 1].replace("''", "'")
    } else {
        v.to_string()
    }
}

/// One `[- ]key: value` YAML line. `indent` is the column of `key` (after any `- `).
#[derive(Debug, Clone, PartialEq)]
struct YamlLine<'a> {
    indent: usize,
    list_item: bool,
    key: &'a str,
    value: String,
}

fn yaml_line(raw: &str) -> Option<YamlLine<'_>> {
    let line = raw.trim_end();
    let body = line.trim_start_matches(' ');
    if body.is_empty() || body.starts_with('#') || body == "---" || body == "..." {
        return None;
    }
    let mut indent = line.len() - body.len();
    let (list_item, body) = match body.strip_prefix("- ") {
        Some(rest) => {
            let trimmed = rest.trim_start_matches(' ');
            indent += 2 + (rest.len() - trimmed.len());
            (true, trimmed)
        }
        None => (false, body),
    };
    // `key:` followed by end-of-line or whitespace (so `a:b` URLs etc. are not split).
    let colon = body
        .char_indices()
        .find(|&(i, c)| c == ':' && body[i + 1..].chars().next().is_none_or(char::is_whitespace))
        .map(|(i, _)| i)?;
    let key = body[..colon].trim();
    if key.is_empty() {
        return None;
    }
    Some(YamlLine {
        indent,
        list_item,
        key,
        value: unquote(strip_comment(body[colon + 1..].trim_start())),
    })
}

/// "2.41 km" / "1.53 mi" -> meters.
fn parse_track_length(v: &str) -> Option<f32> {
    let mut it = v.split_whitespace();
    let num: f32 = it.next()?.parse().ok()?;
    let unit = it.next().unwrap_or("km").to_ascii_lowercase();
    Some(if unit.starts_with("mi") {
        num * 1609.344
    } else if unit == "m" {
        num
    } else {
        num * 1000.0
    })
}

impl SessionInfo {
    /// Structural scan of iRacing's session YAML: tracks the mapping path by indentation,
    /// collects the direct children of `WeekendInfo` and `DriverInfo` and every
    /// `DriverInfo.Drivers` list item as a key/value map (field order does not matter),
    /// then picks the player's entry by `CarIdx == DriverCarIdx`.
    pub fn parse(yaml: &str) -> Self {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut weekend: HashMap<String, String> = HashMap::new();
        let mut driver_info: HashMap<String, String> = HashMap::new();
        let mut drivers: Vec<HashMap<String, String>> = Vec::new();
        let mut item_indent: Option<usize> = None;

        for raw in yaml.lines() {
            let Some(l) = yaml_line(raw) else { continue };
            while stack.last().is_some_and(|(ind, _)| *ind >= l.indent) {
                stack.pop();
            }
            let path: Vec<&str> = stack.iter().map(|(_, k)| k.as_str()).collect();
            match path.as_slice() {
                ["WeekendInfo"] => {
                    weekend.entry(l.key.to_string()).or_insert(l.value.clone());
                }
                ["DriverInfo"] => {
                    driver_info
                        .entry(l.key.to_string())
                        .or_insert(l.value.clone());
                }
                ["DriverInfo", "Drivers"] => {
                    if l.list_item {
                        drivers.push(HashMap::new());
                        item_indent = Some(l.indent);
                    }
                    if item_indent == Some(l.indent) {
                        if let Some(d) = drivers.last_mut() {
                            d.entry(l.key.to_string()).or_insert(l.value.clone());
                        }
                    }
                }
                _ => {}
            }
            if l.value.is_empty() {
                stack.push((l.indent, l.key.to_string()));
            }
        }

        let int = |m: &HashMap<String, String>, k: &str| -> Option<i32> {
            m.get(k).and_then(|v| v.trim().parse().ok())
        };
        let driver_car_idx = int(&driver_info, "DriverCarIdx").unwrap_or(-1);
        let me = drivers
            .iter()
            .find(|d| driver_car_idx >= 0 && int(d, "CarIdx") == Some(driver_car_idx));
        SessionInfo {
            track_display_name: weekend.get("TrackDisplayName").cloned().unwrap_or_default(),
            track_length_m: weekend
                .get("TrackLength")
                .and_then(|v| parse_track_length(v))
                .unwrap_or(0.0),
            track_id: int(&weekend, "TrackID").filter(|id| *id > 0),
            driver_car_idx,
            car_screen_name: me
                .and_then(|d| d.get("CarScreenName").cloned())
                .unwrap_or_default(),
            car_path: me
                .and_then(|d| d.get("CarPath").cloned())
                .unwrap_or_default(),
            user_name: me
                .and_then(|d| d.get("UserName").cloned())
                .unwrap_or_default(),
            car_id: me.and_then(|d| int(d, "CarID")).filter(|id| *id > 0),
        }
    }
}

/// Result of one poll of the shared memory.
#[derive(Debug, Clone)]
pub enum IrsdkEvent {
    /// Sim not running / not in a session. Contains a user-facing reason.
    Disconnected(String),
    /// Connected but no new tick since the last poll.
    NoNewData,
    Sample {
        sample: LiveSample,
        /// `Some` whenever the session-info YAML changed (and on the first sample).
        session_info: Option<SessionInfo>,
    },
}

/// Read access to iRacing's shared memory. Implemented by the Win32 mapping and by
/// in-memory fakes in tests (so the torn-read logic is testable on any OS).
pub trait SharedMemory {
    /// Readable, committed size of the mapping in bytes.
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Copy `len` bytes at `off` (bounds-checked; `None` if out of range).
    fn copy_bytes(&self, off: usize, len: usize) -> Option<Vec<u8>>;
    /// Fresh (volatile) read of the little-endian `i32` at `off`.
    fn read_i32(&self, off: usize) -> Option<i32> {
        self.copy_bytes(off, 4).map(|b| rd_i32(&b, 0))
    }
}

/// Offset of `irsdk_header.sessionInfoUpdate`.
const SESSION_INFO_UPDATE_OFFSET: usize = 12;
/// Copy attempts per poll before giving up on a frame iRacing keeps rewriting.
const MAX_FRAME_ATTEMPTS: usize = 4;

/// No new frame for this long: iRacing crashed. Our own handle keeps its memory, which still
/// says connected, alive.
const STALLED: Duration = Duration::from_secs(30);

/// High-level reader: connect, pick the latest buffer, decode channels.
pub struct IrsdkReader {
    conn: Option<platform::IrsdkConnection>,
    frames: FrameReader,
    last_frame: Instant,
}

impl Default for IrsdkReader {
    fn default() -> Self {
        Self::new()
    }
}

impl IrsdkReader {
    pub fn new() -> Self {
        IrsdkReader {
            conn: None,
            frames: FrameReader::default(),
            last_frame: Instant::now(),
        }
    }

    /// Wait (up to `timeout_ms`) for the next iRacing tick and decode it.
    pub fn poll(&mut self, timeout_ms: u32) -> IrsdkEvent {
        if self.conn.is_none() {
            match platform::IrsdkConnection::open() {
                Ok(c) => {
                    self.conn = Some(c);
                    self.last_frame = Instant::now();
                }
                Err(e) => return IrsdkEvent::Disconnected(format!("{e:#}")),
            }
        }
        let Some(conn) = self.conn.as_ref() else {
            return IrsdkEvent::Disconnected("not connected".into());
        };
        conn.wait_for_data(timeout_ms);
        let mut ev = self.frames.read(conn);
        if !matches!(ev, IrsdkEvent::NoNewData) {
            self.last_frame = Instant::now();
        } else if self.last_frame.elapsed() > STALLED {
            ev = IrsdkEvent::Disconnected("iRacing stopped sending telemetry".into());
        }
        if matches!(ev, IrsdkEvent::Disconnected(_)) {
            self.conn = None;
            self.frames = FrameReader::default();
        }
        ev
    }
}

/// Platform-independent decoding state: var map cache + last seen tick / session update.
#[derive(Debug, Default)]
pub struct FrameReader {
    vars: Option<VarMap>,
    /// `(numVars, varHeaderOffset)` the cached `vars` were parsed from.
    var_key: Option<(i32, i32)>,
    last_tick: Option<i32>,
    last_session_update: Option<i32>,
}

impl FrameReader {
    fn header<M: SharedMemory + ?Sized>(mem: &M) -> std::result::Result<Header, String> {
        let h = mem
            .copy_bytes(0, HEADER_SIZE)
            .ok_or("iRacing shared memory too small")
            .and_then(|b| Header::parse(&b).map_err(|_| "invalid iRacing header"))
            .map_err(str::to_string)?;
        if !h.is_connected() {
            return Err("iRacing running, waiting for a session".into());
        }
        h.validate(mem.len()).map_err(|e| format!("{e:#}"))?;
        Ok(h)
    }

    /// Decode the newest complete frame. Each torn-read retry re-reads the header and
    /// picks the newest buffer afresh (iRacing rotates 3 buffers at 60 Hz).
    pub fn read<M: SharedMemory + ?Sized>(&mut self, mem: &M) -> IrsdkEvent {
        let mut frame = None;
        let mut header = None;
        for _ in 0..MAX_FRAME_ATTEMPTS {
            let h = match Self::header(mem) {
                Ok(h) => h,
                Err(msg) => return IrsdkEvent::Disconnected(msg),
            };
            let key = (h.num_vars, h.var_header_offset);
            if self.vars.is_none() || self.var_key != Some(key) {
                // `validate` guarantees the block is in range.
                let n = h.num_vars as usize;
                let parsed = mem
                    .copy_bytes(h.var_header_offset as usize, n * VAR_HEADER_SIZE)
                    .and_then(|b| VarMap::parse(&b, n).ok());
                let Some(v) = parsed else {
                    return IrsdkEvent::Disconnected("could not read iRacing var headers".into());
                };
                self.vars = Some(v);
                self.var_key = Some(key);
            }
            let Some((idx, vb)) = h.latest_buf() else {
                return IrsdkEvent::NoNewData;
            };
            if Some(vb.tick_count) == self.last_tick {
                return IrsdkEvent::NoNewData;
            }
            let Some(copy) = mem.copy_bytes(vb.buf_offset as usize, h.buf_len as usize) else {
                return IrsdkEvent::Disconnected("telemetry buffer out of range".into());
            };
            // Re-validate after copying: if iRacing started rewriting this buffer meanwhile,
            // its tickCount changed and the copy may be torn.
            let tick_after = mem.read_i32(Header::tick_count_offset(idx));
            if tick_after == Some(vb.tick_count) {
                frame = Some((vb.tick_count, copy));
                header = Some(h);
                break;
            }
        }
        let (Some((tick, data)), Some(h)) = (frame, header) else {
            return IrsdkEvent::NoNewData;
        };
        let Some(vars) = self.vars.as_ref() else {
            return IrsdkEvent::NoNewData;
        };
        self.last_tick = Some(tick);
        let sample = LiveSample::from_buffer(vars, &data);

        let mut session_info = None;
        if Some(h.session_info_update) != self.last_session_update {
            let bytes = mem.copy_bytes(h.session_info_offset as usize, h.session_info_len as usize);
            // Only accept the YAML if it was not rewritten while we copied it; otherwise
            // leave `last_session_update` alone so the next poll retries.
            let stable = mem.read_i32(SESSION_INFO_UPDATE_OFFSET) == Some(h.session_info_update);
            if let (Some(bytes), true) = (bytes, stable) {
                session_info = Some(SessionInfo::parse(&decode_session_yaml(&bytes)));
                self.last_session_update = Some(h.session_info_update);
            }
        }

        IrsdkEvent::Sample {
            sample,
            session_info,
        }
    }
}

/// True while the iRacing sim is running. Opens and closes the shared memory each call.
pub fn sim_connected() -> bool {
    platform::IrsdkConnection::open()
        .ok()
        .and_then(|c| c.copy_bytes(0, HEADER_SIZE))
        .and_then(|b| Header::parse(&b).ok())
        .is_some_and(|h| h.is_connected())
}

#[cfg(windows)]
mod platform {
    use super::{SharedMemory, DATA_VALID_EVENT_NAME, HEADER_SIZE, MEM_MAP_NAME};
    use anyhow::{bail, Result};
    use std::ffi::c_void;
    use std::sync::atomic::{compiler_fence, Ordering};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Memory::{
        MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, VirtualQuery, FILE_MAP_READ,
        MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MEM_COMMIT, PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY,
        PAGE_READWRITE, PAGE_WRITECOPY,
    };
    use windows_sys::Win32::System::Threading::{OpenEventW, WaitForSingleObject};

    /// `SYNCHRONIZE` standard access right.
    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Committed, readable (and not guard / no-access) pages.
    fn readable(mbi: &MEMORY_BASIC_INFORMATION) -> bool {
        let readable_prot = PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY;
        mbi.State == MEM_COMMIT
            && mbi.Protect & readable_prot != 0
            && mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS) == 0
    }

    /// Read-only view of iRacing's memory-mapped file plus its data-valid event.
    pub struct IrsdkConnection {
        file: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        len: usize,
        event: HANDLE,
    }

    impl IrsdkConnection {
        pub fn open() -> Result<Self> {
            let name = wide(MEM_MAP_NAME);
            // SAFETY: `name` is a valid NUL-terminated UTF-16 string that outlives the call.
            let file = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr()) };
            if file.is_null() {
                bail!("iRacing not running (shared memory {MEM_MAP_NAME} not found)");
            }
            // SAFETY: `file` is a valid file-mapping handle; map the whole object read-only.
            let view = unsafe { MapViewOfFile(file, FILE_MAP_READ, 0, 0, 0) };
            if view.Value.is_null() {
                // SAFETY: closing the handle we just opened.
                unsafe { CloseHandle(file) };
                bail!("MapViewOfFile failed for {MEM_MAP_NAME}");
            }
            // SAFETY: zeroed MEMORY_BASIC_INFORMATION is a valid out-parameter.
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: querying our own mapped view; buffer size matches the struct.
            let q = unsafe {
                VirtualQuery(
                    view.Value as *const c_void,
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            };
            // RegionSize covers the run of pages from the view base that share the same
            // state/protection, so every byte below `len` is committed and readable.
            let len = if q != 0 && readable(&mbi) {
                mbi.RegionSize
            } else {
                0
            };
            if len < HEADER_SIZE {
                // SAFETY: releasing resources acquired above.
                unsafe {
                    UnmapViewOfFile(view);
                    CloseHandle(file);
                }
                bail!("iRacing shared memory view is not readable or too small ({len} bytes)");
            }
            let ev_name = wide(DATA_VALID_EVENT_NAME);
            // SAFETY: valid NUL-terminated name; a null result just means "poll instead".
            let event = unsafe { OpenEventW(SYNCHRONIZE_ACCESS, 0, ev_name.as_ptr()) };
            Ok(IrsdkConnection {
                file,
                view,
                len,
                event,
            })
        }

        /// Block until iRacing signals a new tick (or timeout). Returns true if signalled.
        pub fn wait_for_data(&self, timeout_ms: u32) -> bool {
            if self.event.is_null() {
                std::thread::sleep(std::time::Duration::from_millis(u64::from(
                    timeout_ms.min(16),
                )));
                return true;
            }
            // SAFETY: `event` is a valid event handle owned by this struct.
            unsafe { WaitForSingleObject(self.event, timeout_ms) == 0 }
        }
    }

    impl SharedMemory for IrsdkConnection {
        fn len(&self) -> usize {
            self.len
        }

        /// Volatile byte-wise copy: the memory is concurrently written by iRacing, so the
        /// compiler must not cache, elide or reorder these loads.
        fn copy_bytes(&self, off: usize, len: usize) -> Option<Vec<u8>> {
            let end = off.checked_add(len)?;
            if end > self.len {
                return None;
            }
            let base = self.view.Value as *const u8;
            compiler_fence(Ordering::SeqCst);
            // SAFETY: `off..end` lies inside the committed, readable region measured by
            // VirtualQuery in `open`; the view stays mapped for the lifetime of `self`.
            let v = (off..end)
                .map(|i| unsafe { std::ptr::read_volatile(base.add(i)) })
                .collect();
            compiler_fence(Ordering::SeqCst);
            Some(v)
        }

        fn read_i32(&self, off: usize) -> Option<i32> {
            let end = off.checked_add(4)?;
            if end > self.len {
                return None;
            }
            compiler_fence(Ordering::SeqCst);
            // Byte-wise volatile loads: no alignment requirement, never cached by the compiler.
            let mut b = [0u8; 4];
            for (k, byte) in b.iter_mut().enumerate() {
                // SAFETY: `off + k < end <= self.len`, inside the readable mapping.
                *byte =
                    unsafe { std::ptr::read_volatile((self.view.Value as *const u8).add(off + k)) };
            }
            compiler_fence(Ordering::SeqCst);
            Some(i32::from_le_bytes(b))
        }
    }

    impl Drop for IrsdkConnection {
        fn drop(&mut self) {
            // SAFETY: each handle/view was obtained in `open` and is released exactly once.
            unsafe {
                UnmapViewOfFile(self.view);
                CloseHandle(self.file);
                if !self.event.is_null() {
                    CloseHandle(self.event);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::SharedMemory;
    use anyhow::{bail, Result};

    /// Non-Windows stub: iRacing only exists on Windows.
    pub struct IrsdkConnection;

    impl IrsdkConnection {
        pub fn open() -> Result<Self> {
            bail!(
                "iRacing shared memory is only available on Windows; use --replay <lap.csv> to test elsewhere"
            )
        }

        pub fn wait_for_data(&self, _timeout_ms: u32) -> bool {
            false
        }
    }

    impl SharedMemory for IrsdkConnection {
        fn len(&self) -> usize {
            0
        }

        fn copy_bytes(&self, _off: usize, _len: usize) -> Option<Vec<u8>> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put_i32(b: &mut [u8], off: usize, v: i32) {
        b[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn var_header(ty: i32, offset: i32, name: &str) -> Vec<u8> {
        let mut b = vec![0u8; VAR_HEADER_SIZE];
        put_i32(&mut b, 0, ty);
        put_i32(&mut b, 4, offset);
        put_i32(&mut b, 8, 1);
        b[16..16 + name.len()].copy_from_slice(name.as_bytes());
        b[48..52].copy_from_slice(b"desc");
        b[112..113].copy_from_slice(b"m");
        b
    }

    #[test]
    fn header_parses_and_picks_latest_buffer() {
        let mut b = vec![0u8; HEADER_SIZE];
        put_i32(&mut b, 0, 2); // ver
        put_i32(&mut b, 4, 1); // status connected
        put_i32(&mut b, 8, 60);
        put_i32(&mut b, 12, 7);
        put_i32(&mut b, 16, 500);
        put_i32(&mut b, 20, 1000);
        put_i32(&mut b, 24, 3);
        put_i32(&mut b, 28, 144);
        put_i32(&mut b, 32, 3); // numBuf
        put_i32(&mut b, 36, 256);
        let ticks = [(100, 2000), (103, 3000), (102, 4000), (999, 5000)];
        for (i, (t, o)) in ticks.iter().enumerate() {
            put_i32(&mut b, 48 + i * 16, *t);
            put_i32(&mut b, 52 + i * 16, *o);
        }
        let h = Header::parse(&b).unwrap();
        assert_eq!(h.tick_rate, 60);
        assert!(h.is_connected());
        assert_eq!(h.num_vars, 3);
        // Buffer 3 has the highest tick but numBuf == 3 so it must be ignored.
        let (idx, vb) = h.latest_buf().unwrap();
        assert_eq!(idx, 1);
        assert_eq!(vb.buf_offset, 3000);
        assert_eq!(Header::tick_count_offset(1), 64);
        assert!(Header::parse(&b[..50]).is_err());
    }

    #[test]
    fn var_headers_decode_every_type() {
        let mut block = Vec::new();
        block.extend(var_header(4, 0, "LapDistPct"));
        block.extend(var_header(2, 4, "Gear"));
        block.extend(var_header(1, 8, "OnPitRoad"));
        block.extend(var_header(5, 12, "SessionTime"));
        block.extend(var_header(3, 20, "CarLeftRight"));
        let vars = VarMap::parse(&block, 5).unwrap();
        assert_eq!(vars.len(), 5);
        let vh = vars.get("Gear").unwrap();
        assert_eq!(vh.ty, VarType::Int);
        assert_eq!(vh.desc, "desc");
        assert_eq!(vh.unit, "m");

        let mut buf = vec![0u8; 32];
        buf[0..4].copy_from_slice(&0.25f32.to_le_bytes());
        buf[4..8].copy_from_slice(&3i32.to_le_bytes());
        buf[8] = 1;
        buf[12..20].copy_from_slice(&1234.5f64.to_le_bytes());
        buf[20..24].copy_from_slice(&2i32.to_le_bytes());
        let s = LiveSample::from_buffer(&vars, &buf);
        assert!((s.lap_dist_pct - 0.25).abs() < 1e-6);
        assert_eq!([-0.0003, 1.0001, -1.0].map(at_line), [0.0, 1.0, -1.0]);
        assert_eq!(s.gear, 3);
        assert!(s.on_pit_road);
        assert!((s.session_time - 1234.5).abs() < 1e-9);
        assert_eq!(s.car_left_right, Some(2));
        assert!(!s.is_on_track);
        // Missing channels fall back to defaults; truncated buffers do not panic.
        assert_eq!(s.speed, 0.0);
        assert_eq!(vars.f64(&buf[..2], "SessionTime"), None);
    }

    #[test]
    fn session_yaml_extracts_track_and_player_car() {
        let yaml = "---\nWeekendInfo:\n TrackName: limerock 2019 full\n TrackID: 476   # layout id\n TrackDisplayName: \"Lime Rock Park\"\n TrackDisplayNameShort: Lime Rock\n TrackLength: 2.41 km\n WeekendOptions:\n  TrackID: 999\nDriverInfo:\n DriverCarIdx: 1\n Drivers:\n - CarIdx: 0\n   UserName: Pace Car\n   CarScreenName: safety pcporsche911cup\n   CarID: 11\n - CarScreenName: 'Mazda MX-5 Cup'\n   CarPath: mx5 mx52016\n   CarID: 67 # player\n   UserName: \"Driver #1\"\n   CarIdx: 1\nSplitTimeInfo:\n Sectors:\n - CarIdx: 1\n   CarID: 5\n   CarScreenName: Nope\n\0garbage";
        let info = SessionInfo::parse(&decode_cstr(yaml.as_bytes()));
        assert_eq!(info.track_display_name, "Lime Rock Park");
        assert!((info.track_length_m - 2410.0).abs() < 0.5);
        assert_eq!(
            info.track_id,
            Some(476),
            "direct child only, comment stripped"
        );
        assert_eq!(info.driver_car_idx, 1);
        assert_eq!(info.car_screen_name, "Mazda MX-5 Cup");
        assert_eq!(info.car_path, "mx5 mx52016");
        assert_eq!(info.car_id, Some(67));
        assert_eq!(info.combo(), Some((67, 476)));
    }

    #[test]
    fn session_yaml_without_player_entry_has_no_combo() {
        let yaml = "WeekendInfo:\n TrackID: 12\nDriverInfo:\n DriverCarIdx: 3\n Drivers:\n - CarIdx: 0\n   CarID: 1\n";
        let info = SessionInfo::parse(yaml);
        assert_eq!(info.track_id, Some(12));
        assert_eq!(info.car_id, None);
        assert_eq!(info.combo(), None);
    }

    #[test]
    fn quoted_session_values_keep_hashes_inside_escaped_quotes() {
        let line = yaml_line(r#" CarScreenName: "Porsche \"Cup #1\"" # comment"#).unwrap();
        assert_eq!(line.value, r#"Porsche "Cup #1""#);
        let line = yaml_line(" DriverName: O'Brien # comment").unwrap();
        assert_eq!(line.value, "O'Brien");
    }

    #[test]
    fn yaml_line_handles_quotes_and_comments() {
        let l = yaml_line("   - Name: \"a # b\" # c").unwrap();
        assert!(l.list_item);
        assert_eq!(l.indent, 5);
        assert_eq!(l.key, "Name");
        assert_eq!(l.value, "a # b");
        assert_eq!(yaml_line("  Url: http://x").unwrap().value, "http://x");
        assert_eq!(yaml_line("  K: 'it''s'").unwrap().value, "it's");
        assert!(yaml_line("   # only a comment").is_none());
    }

    /// In-memory iRacing mapping; `mutate(call_no, bytes)` runs after every copy to
    /// simulate the sim writing concurrently.
    struct FakeMem {
        bytes: std::cell::RefCell<Vec<u8>>,
        calls: std::cell::Cell<usize>,
        mutate: Mutator,
    }

    type Mutator = Box<dyn Fn(usize, &mut Vec<u8>)>;

    impl SharedMemory for FakeMem {
        fn len(&self) -> usize {
            self.bytes.borrow().len()
        }
        fn copy_bytes(&self, off: usize, len: usize) -> Option<Vec<u8>> {
            let out = self
                .bytes
                .borrow()
                .get(off..off.checked_add(len)?)?
                .to_vec();
            let n = self.calls.get() + 1;
            self.calls.set(n);
            (self.mutate)(n, &mut self.bytes.borrow_mut());
            Some(out)
        }
    }

    const BUF0: usize = 600;
    const BUF_LEN: usize = 16;

    fn set_buf(b: &mut [u8], i: usize, tick: i32, pct: f32) {
        put_i32(b, 48 + i * 16, tick);
        put_i32(b, 52 + i * 16, (BUF0 + i * BUF_LEN) as i32);
        let o = BUF0 + i * BUF_LEN;
        b[o..o + 4].copy_from_slice(&pct.to_le_bytes());
    }

    fn fake_mapping() -> Vec<u8> {
        let mut b = vec![0u8; 700];
        put_i32(&mut b, 0, 2);
        put_i32(&mut b, 4, 1);
        put_i32(&mut b, 8, 60);
        put_i32(&mut b, 12, 1); // sessionInfoUpdate
        put_i32(&mut b, 16, 150);
        put_i32(&mut b, 20, 400);
        put_i32(&mut b, 24, 1);
        put_i32(&mut b, 28, HEADER_SIZE as i32);
        put_i32(&mut b, 32, 3);
        put_i32(&mut b, 36, BUF_LEN as i32);
        b[HEADER_SIZE..HEADER_SIZE + VAR_HEADER_SIZE].copy_from_slice(&var_header(
            4,
            0,
            "LapDistPct",
        ));
        let yaml = b"WeekendInfo:\n TrackID: 7\nDriverInfo:\n DriverCarIdx: 0\n Drivers:\n - CarIdx: 0\n   CarID: 9\n";
        b[400..400 + yaml.len()].copy_from_slice(yaml);
        set_buf(&mut b, 0, 10, 0.10);
        set_buf(&mut b, 1, 11, 0.11);
        set_buf(&mut b, 2, 9, 0.09);
        b
    }

    fn pct_of(ev: &IrsdkEvent) -> Option<f32> {
        match ev {
            IrsdkEvent::Sample { sample, .. } => Some(sample.lap_dist_pct),
            _ => None,
        }
    }

    #[test]
    fn utf8_session_metadata_preserves_localized_names() {
        let mut bytes = fake_mapping();
        let yaml = "WeekendInfo:\n Encoding: UTF8\n TrackID: 7\n TrackDisplayName: \"Autódromo 日本\"\nDriverInfo:\n DriverCarIdx: 0\n Drivers:\n - CarIdx: 0\n   CarID: 9\n";
        put_i32(&mut bytes, 16, yaml.len() as i32);
        bytes[400..400 + yaml.len()].copy_from_slice(yaml.as_bytes());
        let mem = FakeMem {
            bytes: bytes.into(),
            calls: 0.into(),
            mutate: Box::new(|_, _| {}),
        };
        let IrsdkEvent::Sample {
            session_info: Some(info),
            ..
        } = FrameReader::default().read(&mem)
        else {
            panic!("expected a telemetry frame with session metadata");
        };
        assert_eq!(info.combo(), Some((9, 7)));
        assert_eq!(info.track_display_name, "Autódromo 日本");
    }

    #[test]
    fn torn_read_retry_rereads_header_and_picks_fresh_buffer() {
        let mem = FakeMem {
            bytes: fake_mapping().into(),
            calls: 0.into(),
            // Call 3 copies buffer 1 (tick 11). Meanwhile the sim writes 12/13/14 into
            // buffers 2/0/1, so the stale buffer index/tick can never validate again.
            mutate: Box::new(|n, b| {
                if n == 3 {
                    set_buf(b, 2, 12, 0.12);
                    set_buf(b, 0, 13, 0.13);
                    set_buf(b, 1, 14, 0.14);
                }
            }),
        };
        let mut r = FrameReader::default();
        let ev = r.read(&mem);
        assert!((pct_of(&ev).unwrap() - 0.14).abs() < 1e-6, "{ev:?}");
        // Same tick again -> no new data.
        assert!(matches!(r.read(&mem), IrsdkEvent::NoNewData));
    }

    #[test]
    fn session_yaml_rewritten_during_copy_is_retried() {
        let mem = FakeMem {
            bytes: fake_mapping().into(),
            calls: 0.into(),
            // Call 5 is the YAML copy of the first poll: bump sessionInfoUpdate under it.
            mutate: Box::new(|n, b| {
                if n == 5 {
                    put_i32(b, 12, 2);
                }
            }),
        };
        let mut r = FrameReader::default();
        match r.read(&mem) {
            IrsdkEvent::Sample { session_info, .. } => assert!(session_info.is_none()),
            ev => panic!("{ev:?}"),
        }
        set_buf(&mut mem.bytes.borrow_mut(), 0, 20, 0.2);
        match r.read(&mem) {
            IrsdkEvent::Sample { session_info, .. } => {
                assert_eq!(session_info.unwrap().combo(), Some((9, 7)))
            }
            ev => panic!("{ev:?}"),
        }
    }

    #[test]
    fn header_validation_rejects_bad_layouts() {
        let good = Header::parse(&fake_mapping()).unwrap();
        assert!(good.validate(700).is_ok());
        assert!(good.validate(620).is_err(), "buffers past the mapping");
        let mut h = good.clone();
        h.ver = 1;
        assert!(h.validate(700).is_err());
        let mut h = good.clone();
        h.num_vars = i32::MAX;
        assert!(h.validate(700).is_err());
        let mut h = good.clone();
        h.buf_len = 0;
        assert!(h.validate(700).is_err());
        let mut h = good.clone();
        h.var_buf[1].buf_offset = -16;
        assert!(h.validate(700).is_err());
        let mut h = good;
        h.session_info_offset = i32::MAX;
        assert!(h.validate(700).is_err());
    }

    #[test]
    fn track_length_units() {
        assert_eq!(parse_track_length("2.5 km"), Some(2500.0));
        assert!((parse_track_length("1 mi").unwrap() - 1609.344).abs() < 1e-3);
        assert_eq!(parse_track_length("abc"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn stub_reports_unavailable() {
        let mut r = IrsdkReader::new();
        assert!(matches!(r.poll(1), IrsdkEvent::Disconnected(_)));
    }
}
