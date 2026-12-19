//! Optional NVIDIA NIM race engineer: one short feet-and-hands radio call per completed
//! lap about the worst Turn, with a deterministic offline fallback and a strict delivery
//! gate (on track, on a straight, traffic clear, and >= 4.5 s before the next cue).

use crate::telemetry::{CueKind, LapComparison, TurnDelta};
use serde_json::{json, Value};
use std::sync::mpsc::Sender;
use std::time::Duration;

pub const NIM_URL: &str = "https://integrate.api.nvidia.com/v1/chat/completions";
pub const DEFAULT_MODEL: &str = "meta/llama-3.3-70b-instruct";
pub const MAX_WORDS: usize = 20;
/// |lateral G| below this counts as "on a straight".
pub const STRAIGHT_MAX_LAT_G: f32 = 0.25;
/// Never start talking closer than this (reference seconds) to the next brake/lift cue.
pub const RADIO_MIN_TIME_TO_CUE_S: f64 = 4.5;
/// Never start talking while the driver is on the brakes.
pub const RADIO_MAX_BRAKE: f32 = 0.10;
const G: f32 = crate::telemetry::G;

const SYSTEM_PROMPT: &str = "You are a concise motorsport driving coach on team radio. \
You get JSON comparing the driver's lap to a faster reference lap, turn by turn \
(worst_turns, worst first). Give exactly ONE radio call, max 20 words, about ONLY the first \
(worst) turn, starting with 'Turn N:'. It must be a feet-and-hands instruction the driver can \
act on in the next corner: brake earlier/later in meters, brake harder/softer, hold light \
brake deeper instead of coasting, one smooth throttle squeeze instead of double-pumping, \
less/more steering, or no brake needed (just lift). STRICTLY FORBIDDEN: any speed or speedo \
numbers (no km/h, kph, mph, apex speed), the word 'zone', greetings, fluff. \
Examples: 'Turn 1: brake 5 meters later, hold light brake deeper, and squeeze throttle once as you unwind.' \
'Turn 5: no brake needed, just a brief lift before turn-in.' \
'Turn 3: too much steering, open your hands earlier and let it roll.'";

/// Everything the radio delivery gate looks at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeliveryContext {
    pub lat_accel_ms2: f32,
    /// `irsdk_CarLeftRight`: 0 off, 1 clear, >= 2 car(s) alongside, `None` = unknown.
    pub car_left_right: Option<i32>,
    pub on_track: bool,
    pub on_pit_road: bool,
    /// Brake pedal 0..1.
    pub brake: f32,
    /// Reference-lap seconds until the next brake / lift cue point.
    pub time_to_next_cue_s: f64,
}

/// A queued radio call is only spoken when ALL hold: on track and off pit road, on a
/// straight (`|lat G| < 0.25`), traffic *known* clear, off the brakes, and at least
/// 4.5 s before the next cue, so it never talks into Turn 1 or over a countdown.
pub fn can_deliver(c: &DeliveryContext) -> bool {
    c.on_track
        && !c.on_pit_road
        && c.lat_accel_ms2.is_finite()
        && (c.lat_accel_ms2 / G).abs() < STRAIGHT_MAX_LAT_G
        && matches!(c.car_left_right, Some(0..=1))
        && c.brake.is_finite()
        && c.brake < RADIO_MAX_BRAKE
        && !c.time_to_next_cue_s.is_nan()
        && c.time_to_next_cue_s >= RADIO_MIN_TIME_TO_CUE_S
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
    if words.len() > max {
        s = s.trim_end_matches([',', ';', ':']).to_string();
        if !s.ends_with('.') {
            s.push('.');
        }
    }
    s
}

/// True when a call quotes speed numbers or says "zone" (rejected, fallback used).
pub fn breaks_radio_rules(text: &str) -> bool {
    let t = text.to_lowercase();
    [
        "km/h",
        "kph",
        "kmh",
        "mph",
        "km per",
        "kilomet",
        "miles per",
        "zone",
        "speedo",
    ]
    .iter()
    .any(|w| t.contains(w))
}

/// Deterministic local radio call for the worst turn.
pub fn fallback_call(cmp: &LapComparison) -> String {
    let Some(z) = cmp.worst_turns.first() else {
        return "Clean lap, keep pushing.".to_string();
    };
    if z.time_loss_s <= 0.02 {
        return format!(
            "Good lap, {:+.2} to reference. Keep that rhythm.",
            cmp.total_delta_s
        );
    }
    truncate_words(&turn_advice(z), MAX_WORDS)
}

/// "a", "a and b", "a, b, and c"
fn join_and(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// One feet-and-hands instruction for a turn: up to 3 clauses, most important first,
/// never longer than `MAX_WORDS`, never a speed number.
fn turn_advice(z: &TurnDelta) -> String {
    let turn = format!("Turn {}", z.turn);
    if z.unnecessary_brake {
        return if z.kind == CueKind::Lift {
            format!("{turn}: no brake needed\u{2014}just a brief lift before turn-in.")
        } else {
            format!("{turn}: no brake needed\u{2014}stay flat and let it roll.")
        };
    }
    let mut acts: Vec<String> = Vec::new();
    if let Some(bd) = z.brake_diff_m {
        if bd.abs() >= 4.0 {
            let dir = if bd < 0.0 { "later" } else { "earlier" };
            acts.push(format!("brake {:.0} meters {dir}", bd.abs()));
        }
    }
    if z.abs_diff_s >= 0.30 {
        acts.push("ease the initial brake pressure off ABS".to_string());
    } else if z.peak_brake_diff >= 12.0 {
        acts.push("ease the initial brake pressure".to_string());
    } else if z.peak_brake_diff <= -12.0 && z.kind == CueKind::Brake && z.driver.abs_s < 0.30 {
        acts.push("hit the brake harder at the start".to_string());
    }
    if z.coast_diff_s >= 0.25 {
        acts.push("hold light brake deeper".to_string());
    }
    if z.throttle_double_pumps >= 1 {
        acts.push("squeeze throttle once as you unwind".to_string());
    }
    if z.excess_steer_deg >= 15.0 {
        acts.push("too much steering\u{2014}open your hands earlier and let it roll".to_string());
    }
    if acts.is_empty() {
        acts.push(if z.kind == CueKind::Lift {
            "shorter lift and back to throttle earlier".to_string()
        } else {
            "release the brake smoothly and squeeze throttle earlier".to_string()
        });
    }
    // Greedily keep clauses while the whole call fits in MAX_WORDS.
    let mut kept: Vec<String> = Vec::new();
    for a in acts {
        let mut trial = kept.clone();
        trial.push(a);
        let text = format!("{turn}: {}.", join_and(&trial));
        if text.split_whitespace().count() <= MAX_WORDS || kept.is_empty() {
            kept = trial;
        }
        if kept.len() == 3 {
            break;
        }
    }
    format!("{turn}: {}.", join_and(&kept))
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
        let call = truncate_words(text, MAX_WORDS);
        if breaks_radio_rules(&call) {
            anyhow::bail!("NIM call broke the radio rules: {call:?}");
        }
        Ok(call)
    }

    fn should_call_nim(&self, cmp: &LapComparison) -> bool {
        self.has_key()
            && cmp
                .worst_turns
                .first()
                .is_some_and(|z| z.time_loss_s > 0.02)
    }

    /// Blocking: NIM when a key is configured, deterministic fallback otherwise / on error.
    pub fn radio_call(&self, cmp: &LapComparison) -> String {
        if !self.should_call_nim(cmp) {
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

    fn summary(first: f64, coast: f64, time: f64) -> WindowSummary {
        WindowSummary {
            first_brake_pct: first,
            peak_brake_pct: 90.0,
            min_kmh: 95.0,
            exit_kmh: 120.0,
            coast_s: coast,
            abs_s: 0.0,
            min_gear: 3,
            peak_steer_deg: 60.0,
            throttle_pumps: 0,
            time_s: time,
        }
    }

    fn delta(turn: usize, kind: CueKind) -> TurnDelta {
        TurnDelta {
            turn,
            kind,
            dist_pct: 31.5,
            target_gear: 3,
            time_loss_s: 0.31,
            brake_diff_m: None,
            peak_brake_diff: 0.0,
            abs_diff_s: 0.0,
            unnecessary_brake: false,
            coast_diff_s: 0.0,
            throttle_double_pumps: 0,
            excess_steer_deg: 0.0,
            driver: summary(30.0, 0.1, 3.3),
            reference: summary(30.5, 0.1, 3.0),
        }
    }

    fn cmp_with(z: TurnDelta) -> LapComparison {
        LapComparison {
            driver_lap_s: 61.0,
            ref_lap_s: 60.0,
            total_delta_s: 1.0,
            worst_turns: vec![z],
        }
    }

    fn assert_radio_clean(call: &str) {
        let l = call.to_lowercase();
        assert!(
            !l.contains("kph") && !l.contains("km/h") && !l.contains("kmh"),
            "{call}"
        );
        assert!(!l.contains("zone"), "{call}");
        assert!(!breaks_radio_rules(call), "{call}");
        assert!(call.split_whitespace().count() <= MAX_WORDS, "{call}");
    }

    fn ctx() -> DeliveryContext {
        DeliveryContext {
            lat_accel_ms2: 0.0,
            car_left_right: Some(1),
            on_track: true,
            on_pit_road: false,
            brake: 0.0,
            time_to_next_cue_s: 10.0,
        }
    }

    #[test]
    fn delivery_gate() {
        assert!(can_deliver(&ctx()));
        assert!(can_deliver(&DeliveryContext {
            lat_accel_ms2: -2.0,
            car_left_right: Some(0),
            ..ctx()
        }));
        let no = |c: DeliveryContext, why: &str| assert!(!can_deliver(&c), "{why}");
        no(
            DeliveryContext {
                lat_accel_ms2: 2.6,
                ..ctx()
            },
            "0.27 G is a corner",
        );
        no(
            DeliveryContext {
                car_left_right: Some(2),
                ..ctx()
            },
            "car left",
        );
        no(
            DeliveryContext {
                car_left_right: Some(4),
                ..ctx()
            },
            "cars both sides",
        );
        no(
            DeliveryContext {
                car_left_right: None,
                ..ctx()
            },
            "unknown traffic",
        );
        no(
            DeliveryContext {
                car_left_right: Some(-1),
                ..ctx()
            },
            "invalid traffic",
        );
        no(
            DeliveryContext {
                on_track: false,
                ..ctx()
            },
            "not on track",
        );
        no(
            DeliveryContext {
                on_pit_road: true,
                ..ctx()
            },
            "pit road",
        );
        no(
            DeliveryContext {
                lat_accel_ms2: f32::NAN,
                ..ctx()
            },
            "NaN",
        );
        no(
            DeliveryContext {
                brake: 0.5,
                ..ctx()
            },
            "braking",
        );
    }

    #[test]
    fn radio_quiet_zone_before_cues() {
        // Lime Rock: S/F -> Turn 1 brake point is ~2.5 s. Never talk into it.
        no_talk(2.5);
        no_talk(4.49);
        no_talk(0.0);
        no_talk(f64::NAN);
        assert!(can_deliver(&DeliveryContext {
            time_to_next_cue_s: 4.5,
            ..ctx()
        }));
        assert!(can_deliver(&DeliveryContext {
            time_to_next_cue_s: f64::INFINITY,
            ..ctx()
        }));
    }

    fn no_talk(t: f64) {
        assert!(
            !can_deliver(&DeliveryContext {
                time_to_next_cue_s: t,
                ..ctx()
            }),
            "{t}"
        );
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
        assert_eq!(truncate_words("  \"Brake later.\"  ", 20), "Brake later.");
    }

    #[test]
    fn fallback_is_one_feet_and_hands_instruction() {
        let mut z = delta(1, CueKind::Brake);
        z.brake_diff_m = Some(-5.0);
        z.coast_diff_s = 0.4;
        z.throttle_double_pumps = 1;
        let call = fallback_call(&cmp_with(z));
        assert_eq!(
            call,
            "Turn 1: brake 5 meters later, hold light brake deeper, and squeeze throttle once as you unwind."
        );
        assert_radio_clean(&call);

        let mut z = delta(1, CueKind::Brake);
        z.brake_diff_m = Some(-11.5);
        z.peak_brake_diff = -12.2;
        z.driver.abs_s = 0.8;
        z.abs_diff_s = -0.9;
        z.coast_diff_s = 1.85;
        z.throttle_double_pumps = 2;
        let call = fallback_call(&cmp_with(z));
        assert_eq!(
            call,
            "Turn 1: brake 12 meters later, hold light brake deeper, and squeeze throttle once as you unwind."
        );
        assert_radio_clean(&call);

        let mut z = delta(5, CueKind::Lift);
        z.unnecessary_brake = true;
        let call = fallback_call(&cmp_with(z));
        assert_eq!(
            call,
            "Turn 5: no brake needed\u{2014}just a brief lift before turn-in."
        );
        assert_radio_clean(&call);

        let mut z = delta(3, CueKind::Brake);
        z.excess_steer_deg = 25.0;
        let call = fallback_call(&cmp_with(z));
        assert_eq!(
            call,
            "Turn 3: too much steering\u{2014}open your hands earlier and let it roll."
        );
        assert_radio_clean(&call);

        // Everything wrong at once: still one short call, worst things first, no speeds.
        let mut z = delta(7, CueKind::Brake);
        z.brake_diff_m = Some(12.0);
        z.peak_brake_diff = 20.0;
        z.abs_diff_s = 0.6;
        z.coast_diff_s = 0.5;
        z.throttle_double_pumps = 2;
        z.excess_steer_deg = 30.0;
        let call = fallback_call(&cmp_with(z));
        assert!(
            call.starts_with("Turn 7: brake 12 meters earlier"),
            "{call}"
        );
        assert_radio_clean(&call);

        // Nothing specific: still an instruction, still no apex speed.
        let call = fallback_call(&cmp_with(delta(2, CueKind::Brake)));
        assert!(call.starts_with("Turn 2: "), "{call}");
        assert_radio_clean(&call);

        let empty = LapComparison {
            driver_lap_s: 0.0,
            ref_lap_s: 0.0,
            total_delta_s: 0.0,
            worst_turns: vec![],
        };
        assert_eq!(fallback_call(&empty), "Clean lap, keep pushing.");
    }

    #[test]
    fn rule_filter_rejects_speeds_and_zones() {
        assert!(breaks_radio_rules("Turn 4: carry 104 km/h at the apex."));
        assert!(breaks_radio_rules("Zone 2: brake later."));
        assert!(breaks_radio_rules("Turn 2: 95 kph minimum."));
        assert!(!breaks_radio_rules("Turn 2: brake 5 meters later."));
        assert!(SYSTEM_PROMPT.contains("FORBIDDEN"));
    }

    #[test]
    fn no_key_uses_fallback_without_network() {
        let coach = NimCoach::new("", "");
        assert!(!coach.has_key());
        let mut z = delta(1, CueKind::Brake);
        z.brake_diff_m = Some(8.0);
        z.coast_diff_s = 0.7;
        let cmp = cmp_with(z);
        let (tx, rx) = std::sync::mpsc::channel();
        coach.radio_call_async(cmp.clone(), 3, 7, tx);
        let msg = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!((msg.session_gen, msg.lap), (3, 7));
        let call = msg.text;
        assert_eq!(call, fallback_call(&cmp));
        assert_eq!(
            call,
            "Turn 1: brake 8 meters earlier and hold light brake deeper."
        );
        assert_radio_clean(&call);
    }

    #[test]
    fn fast_lap_skips_nim_even_with_key() {
        let coach = NimCoach::new("nvapi-test-key", "");
        assert!(coach.has_key());
        let mut fast = delta(1, CueKind::Brake);
        fast.time_loss_s = 0.02;
        let cmp = LapComparison {
            driver_lap_s: 59.8,
            ref_lap_s: 60.0,
            total_delta_s: -0.2,
            worst_turns: vec![fast],
        };
        assert!(!coach.should_call_nim(&cmp));
        assert_eq!(coach.radio_call(&cmp), fallback_call(&cmp));

        let mut slow = delta(1, CueKind::Brake);
        slow.time_loss_s = 0.15;
        assert!(coach.should_call_nim(&cmp_with(slow)));
    }
}
