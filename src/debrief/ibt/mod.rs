pub mod analyzer;
pub mod lockups;
pub mod parser;
pub mod sample;
pub mod types;

pub fn format_lap_time(seconds: Option<f64>) -> String {
    match seconds {
        Some(s) if s.is_finite() => {
            let neg = s < 0.0;
            let abs = s.abs();
            let mins = (abs / 60.0).floor() as u64;
            let rem = abs - (mins as f64) * 60.0;
            format!("{}{}:{:06.3}", if neg { "-" } else { "" }, mins, rem)
        }
        _ => "—".to_string(),
    }
}

pub fn format_delta(seconds: Option<f64>, digits: usize) -> String {
    match seconds {
        Some(s) if s.is_finite() => {
            let sign = if s > 0.0005 {
                "+"
            } else if s < -0.0005 {
                "-"
            } else {
                ""
            };
            format!("{}{:.*}s", sign, digits, s.abs())
        }
        _ => "—".to_string(),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{} B", bytes)
    }
}
