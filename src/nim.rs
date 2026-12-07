//! Optional NVIDIA NIM race engineer: one short radio call per completed lap, with a
//! deterministic offline fallback and "only on a straight, no car alongside" delivery.

use crate::telemetry::{LapComparison, ZoneDelta};
use serde_json::{json, Value};
use std::sync::mpsc::Sender;
use std::time::Duration;

pub const NIM_URL: &str = "https://integrate.api.nvidia.com/v1/chat/completions";
pub const DEFAULT_MODEL: &str = "meta/llama-3.3-70b-instruct";
pub const MAX_WORDS: usize = 22;
/// |lateral G| below this counts as "on a straight".
pub const STRAIGHT_MAX_LAT_G: f32 = 0.30;
const G: f32 = 9.81;

const SYSTEM_PROMPT: &str = "You are a concise motorsport race engineer on team radio. \
Given a JSON summary comparing the driver's lap to a faster reference lap, give ONE short, \
actionable radio call (max 22 words) focused ONLY on the #1 worst braking zone. \
Use concrete numbers (meters earlier/later, gear, km/h, coasting). No fluff, no greetings.";

/// Radio calls are only delivered on track, on a straight, with traffic *known* to be
/// clear. `car_left_right` follows `irsdk_CarLeftRight` (0 = off, 1 = clear, >= 2 = car(s)
/// alongside); `None` (channel missing) is not treated as clear.
pub fn can_deliver(lat_accel_ms2: f32, car_left_right: Option<i32>, on_track: bool) -> bool {
    on_track
        && lat_accel_ms2.is_finite()
        && (lat_accel_ms2 / G).abs() < STRAIGHT_MAX_LAT_G
        && matches!(car_left_right, Some(0..=1))
}

/// A finished radio call tagged with the session generation and lap it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioCall {
    pub session_gen: u64,
    pub lap: u64,
    pub text: String,
}

/// Clamp a radio call to `max` words, single line.
pub fn truncate_words(text: &str, max: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut s = words[..words.len().min(max)].join(" ");
    s = s.trim_matches(|c| c == '"' || c == '\'').to_string();
    if words.len() > max && !s.ends_with('.') {
        s.push('.');
    }
    s
}

/// Deterministic local radio call from the worst zone.
pub fn fallback_call(cmp: &LapComparison) -> String {
    let Some(z) = cmp.worst_zones.first() else {
        return "Clean lap, keep pushing.".to_string();
    };
    if z.time_loss_s <= 0.02 {
        return format!(
            "Good lap, {:+.2} to reference. Keep that rhythm.",
            cmp.total_delta_s
        );
    }
    truncate_words(&zone_advice(z), MAX_WORDS)
}

fn zone_advice(z: &ZoneDelta) -> String {
    let (d, r) = (&z.driver, &z.reference);
    let mut parts = vec![format!(
        "Zone {}: lost {:.2} seconds.",
        z.zone, z.time_loss_s
    )];
    if let Some(bd) = z.brake_diff_m {
        if bd.abs() >= 4.0 {
            let dir = if bd < 0.0 { "later" } else { "earlier" };
            parts.push(format!("Brake {:.0} meters {dir}.", bd.abs()));
        }
    }
    if d.coast_s - r.coast_s >= 0.35 {
        parts.push(format!("Cut {:.1}s coasting, trail deeper.", d.coast_s));
    } else if r.min_kmh - d.min_kmh >= 4.0 {
        parts.push(format!("Carry {:.0} km/h at the apex.", r.min_kmh));
    } else if d.min_gear > 0 && r.min_gear > 0 && d.min_gear != r.min_gear {
        parts.push(format!("Use gear {}.", r.min_gear));
    }
    parts.join(" ")
}

#[derive(Clone)]
pub struct NimCoach {
    api_key: String,
    model: String,
    agent: ureq::Agent,
}

impl NimCoach {
    pub fn new(api_key: &str, model: &str) -> Self {
        let model = if model.trim().is_empty() {
            DEFAULT_MODEL
        } else {
            model.trim()
        };
        NimCoach {
            api_key: api_key.trim().to_string(),
            model: model.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build(),
        }
    }

    pub fn has_key(&self) -> bool {
        !self.api_key.is_empty()
    }

    fn ask_nim(&self, cmp: &LapComparison) -> anyhow::Result<String> {
        let body = json!({
            "model": self.model,
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": cmp.to_compact_json()},
            ],
            "temperature": 0.3,
            "max_tokens": 60,
            "stream": false,
        });
        let resp: Value = self
            .agent
            .post(NIM_URL)
            .set("Authorization", &format!("Bearer {}", self.api_key))
            .set("Accept", "application/json")
            .send_json(body)?
            .into_json()?;
        let text = resp["choices"][0]["message"]["content"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("NIM response without content"))?;
        Ok(truncate_words(text, MAX_WORDS))
    }

    /// Blocking: NIM when a key is configured, deterministic fallback otherwise / on error.
    pub fn radio_call(&self, cmp: &LapComparison) -> String {
        if cmp.worst_zones.is_empty() || !self.has_key() {
            return fallback_call(cmp);
        }
        match self.ask_nim(cmp) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[NIM] falling back to local call ({e:#})");
                fallback_call(cmp)
            }
        }
    }

    /// Non-blocking: runs the request on a short-lived thread and sends the call, tagged
    /// with `(session_gen, lap)`, to `tx`.
    pub fn radio_call_async(
        &self,
        cmp: LapComparison,
        session_gen: u64,
        lap: u64,
        tx: Sender<RadioCall>,
    ) {
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("nim-radio".into())
            .spawn(move || {
                let _ = tx.send(RadioCall {
                    session_gen,
                    lap,
                    text: me.radio_call(&cmp),
                });
            });
        if let Err(e) = spawned {
            eprintln!("[NIM] could not spawn request thread: {e}");
        }
    }
}

/// Speak a radio call with the built-in Windows speech synthesizer (no extra deps).
/// Even spawning PowerShell can take tens of milliseconds, so the spawn itself happens on
/// a background thread and never touches the 60 Hz telemetry loop. No-op elsewhere.
pub fn speak_async(text: &str) {
    let text = text.to_string();
    let spawned = std::thread::Builder::new()
        .name("tts".into())
        .spawn(move || spawn_tts_process(&text));
    if let Err(e) = spawned {
        eprintln!("[TTS] could not spawn thread: {e}");
    }
}

fn spawn_tts_process(text: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // The text travels via an environment variable, never through the command line,
        // so LLM output can't inject PowerShell.
        let script = "Add-Type -AssemblyName System.Speech; \
            $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
            $s.Rate = 2; $s.Speak($env:IRCOACH_TTS)";
        let res = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                script,
            ])
            .env("IRCOACH_TTS", text)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
        if let Err(e) = res {
            eprintln!("[TTS] {e}");
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::WindowSummary;

    fn summary(first: f64, min_kmh: f64, coast: f64, time: f64) -> WindowSummary {
        WindowSummary {
            first_brake_pct: first,
            peak_brake_pct: 90.0,
            min_kmh,
            exit_kmh: 120.0,
            coast_s: coast,
            abs_s: 0.0,
            min_gear: 3,
            time_s: time,
        }
    }

    fn cmp_with(z: ZoneDelta) -> LapComparison {
        LapComparison {
            driver_lap_s: 61.0,
            ref_lap_s: 60.0,
            total_delta_s: 1.0,
            worst_zones: vec![z],
        }
    }

    #[test]
    fn delivery_gate() {
        assert!(can_deliver(0.0, Some(1), true));
        assert!(can_deliver(-2.5, Some(0), true));
        assert!(!can_deliver(3.5, Some(1), true), "0.36 G is a corner");
        assert!(!can_deliver(0.0, Some(2), true), "car left");
        assert!(!can_deliver(0.0, Some(4), true), "cars both sides");
        assert!(!can_deliver(0.0, None, true), "unknown traffic");
        assert!(!can_deliver(0.0, Some(-1), true), "invalid traffic value");
        assert!(!can_deliver(0.0, Some(1), false), "not on track");
        assert!(!can_deliver(f32::NAN, Some(1), true));
    }

    #[test]
    fn word_truncation() {
        let long = (0..40)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let t = truncate_words(&long, MAX_WORDS);
        assert_eq!(t.split_whitespace().count(), MAX_WORDS);
        assert!(t.ends_with('.'));
        assert_eq!(truncate_words("  \"Brake later.\"  ", 22), "Brake later.");
    }

    #[test]
    fn fallback_mentions_brake_point_and_apex() {
        let z = ZoneDelta {
            zone: 4,
            dist_pct: 31.5,
            target_gear: 3,
            time_loss_s: 0.31,
            brake_diff_m: Some(-12.0),
            driver: summary(30.0, 95.0, 0.1, 3.3),
            reference: summary(30.5, 104.0, 0.1, 3.0),
        };
        let call = fallback_call(&cmp_with(z));
        assert!(call.starts_with("Zone 4: lost 0.31 seconds."), "{call}");
        assert!(call.contains("Brake 12 meters later."), "{call}");
        assert!(call.contains("Carry 104 km/h"), "{call}");
        assert!(call.split_whitespace().count() <= MAX_WORDS);

        let empty = LapComparison {
            driver_lap_s: 0.0,
            ref_lap_s: 0.0,
            total_delta_s: 0.0,
            worst_zones: vec![],
        };
        assert_eq!(fallback_call(&empty), "Clean lap, keep pushing.");
    }

    #[test]
    fn no_key_uses_fallback_without_network() {
        let coach = NimCoach::new("", "");
        assert!(!coach.has_key());
        let z = ZoneDelta {
            zone: 1,
            dist_pct: 10.0,
            target_gear: 2,
            time_loss_s: 0.5,
            brake_diff_m: Some(8.0),
            driver: summary(10.0, 80.0, 0.9, 3.5),
            reference: summary(9.7, 82.0, 0.2, 3.0),
        };
        let cmp = cmp_with(z);
        let (tx, rx) = std::sync::mpsc::channel();
        coach.radio_call_async(cmp.clone(), 3, 7, tx);
        let msg = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((msg.session_gen, msg.lap), (3, 7));
        let call = msg.text;
        assert_eq!(call, fallback_call(&cmp));
        assert!(call.contains("Brake 8 meters earlier."));
        assert!(call.contains("coasting"));
    }
}
