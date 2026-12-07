//! Transparent, borderless, always-on-top, click-through overlay (eframe/egui) with a
//! rolling distance-aligned dual trace (reference vs. live) and a HUD strip.
//!
//! The overlay only *reads* `LiveState`; the 60 Hz telemetry/beep loop runs on its own
//! thread and never waits for rendering.

use crate::config::{Config, OverlayConfig};
use crate::telemetry::{BrakeZone, RefLookup};
use eframe::egui::{
    self, pos2, Align, Align2, Color32, FontId, Layout, RichText, Sense, Shape, Stroke,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// One point of the driver's live trace.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TracePoint {
    /// Continuous lap position: completed laps + LapDistPct (never wraps).
    pub pos: f64,
    /// Session time (s).
    pub t: f64,
    pub brake: f32,
    pub throttle: f32,
    pub speed_kmh: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NextZoneHud {
    pub index: usize,
    pub gear: i32,
    pub min_speed_kmh: f32,
    pub dist_m: f64,
    pub is_light: bool,
}

/// Everything the overlay renders. Shared as `Arc<Mutex<LiveState>>`.
#[derive(Debug, Clone)]
pub struct LiveState {
    pub status: String,
    pub connected: bool,
    pub track: String,
    pub car: String,
    /// Current continuous lap position (see `TracePoint::pos`).
    pub pos: f64,
    pub speed_kmh: f32,
    /// Live delta to the reference lap (negative = faster).
    pub delta_s: Option<f64>,
    pub last_lap_delta_s: Option<f64>,
    pub next_zone: Option<NextZoneHud>,
    pub radio: Option<String>,
    pub last_cue: Option<String>,
    pub trace: VecDeque<TracePoint>,
    pub trace_seconds: f64,
    pub reference: Option<Arc<RefLookup>>,
    pub zones: Arc<Vec<BrakeZone>>,
    pub track_length_m: f64,
}

impl Default for LiveState {
    fn default() -> Self {
        LiveState {
            status: "starting".into(),
            connected: false,
            track: String::new(),
            car: String::new(),
            pos: 0.0,
            speed_kmh: 0.0,
            delta_s: None,
            last_lap_delta_s: None,
            next_zone: None,
            radio: None,
            last_cue: None,
            trace: VecDeque::with_capacity(512),
            trace_seconds: 7.0,
            reference: None,
            zones: Arc::new(Vec::new()),
            track_length_m: 0.0,
        }
    }
}

impl LiveState {
    /// Append a live point and drop everything older than `trace_seconds`.
    /// A backwards jump (reset/tow) or big forward jump (teleport) clears the trace.
    pub fn push_trace(&mut self, p: TracePoint) {
        if let Some(last) = self.trace.back() {
            if p.pos < last.pos - 0.005 || p.pos > last.pos + 0.2 || p.t < last.t {
                self.trace.clear();
            }
        }
        self.pos = p.pos;
        self.trace.push_back(p);
        while let Some(front) = self.trace.front() {
            if front.t < p.t - self.trace_seconds {
                self.trace.pop_front();
            } else {
                break;
            }
        }
    }
}

pub type SharedState = Arc<Mutex<LiveState>>;

/// Lock ignoring poisoning (a panicked writer must not kill the overlay or the beeps).
pub fn lock(state: &SharedState) -> MutexGuard<'_, LiveState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct OverlayOptions {
    pub unlock: bool,
    pub config_path: PathBuf,
    pub overlay: OverlayConfig,
    /// Set by the overlay on exit; when set by the worker, the overlay closes.
    pub shutdown: Arc<AtomicBool>,
}

/// Repaint interval while idle / disconnected (~4 Hz).
const IDLE_REPAINT: Duration = Duration::from_millis(250);

/// Repaint interval: the configured fps while live, ~4 Hz while disconnected.
pub fn repaint_interval(connected: bool, fps: u32) -> Duration {
    if connected {
        Duration::from_millis(u64::from(1000 / fps.clamp(1, 240)))
    } else {
        IDLE_REPAINT
    }
}

fn red() -> Color32 {
    Color32::from_rgb(255, 64, 64)
}
fn green() -> Color32 {
    Color32::from_rgb(64, 230, 110)
}
fn cyan() -> Color32 {
    Color32::from_rgb(70, 210, 255)
}
fn amber() -> Color32 {
    Color32::from_rgb(255, 196, 64)
}
fn grey() -> Color32 {
    Color32::from_rgb(170, 170, 170)
}
fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

pub fn run_overlay(state: SharedState, opts: OverlayOptions) -> anyhow::Result<()> {
    let o = &opts.overlay;
    let viewport = egui::ViewportBuilder::default()
        .with_title("iRacing Coach")
        .with_inner_size([o.width, o.height])
        .with_position([o.x, o.y])
        .with_transparent(true)
        .with_decorations(false)
        .with_always_on_top()
        .with_resizable(opts.unlock)
        .with_taskbar(opts.unlock)
        .with_mouse_passthrough(!opts.unlock);
    let native = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let app = OverlayApp {
        state,
        opts,
        saved_msg: None,
    };
    eframe::run_native(
        "iracing-coach",
        native,
        Box::new(
            move |_cc: &eframe::CreationContext<'_>| -> Result<Box<dyn eframe::App>, Box<dyn std::error::Error + Send + Sync>> {
                Ok(Box::new(app))
            },
        ),
    )
    .map_err(|e| anyhow::anyhow!("overlay window failed: {e}"))
}

struct OverlayApp {
    state: SharedState,
    opts: OverlayOptions,
    saved_msg: Option<String>,
}

impl OverlayApp {
    fn save_geometry(&mut self, ctx: &egui::Context) {
        let (outer, inner) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect));
        let Some(outer) = outer else {
            self.saved_msg = Some("window position unknown".into());
            return;
        };
        let size = inner.map(|r| r.size()).unwrap_or_else(|| outer.size());
        self.saved_msg = Some(
            match Config::save_overlay_geometry(
                &self.opts.config_path,
                outer.min.x,
                outer.min.y,
                size.x,
                size.y,
            ) {
                Ok(()) => format!(
                    "saved {:.0},{:.0} {:.0}x{:.0} to {}",
                    outer.min.x,
                    outer.min.y,
                    size.x,
                    size.y,
                    self.opts.config_path.display()
                ),
                Err(e) => format!("save failed: {e:#}"),
            },
        );
    }

    fn unlock_controls(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let drag = ui.interact(ui.max_rect(), egui::Id::new("overlay-drag"), Sense::drag());
        if drag.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new("UNLOCKED - drag to move, drag edges to resize").color(amber()));
            if ui.button("Save position").clicked() {
                self.save_geometry(ctx);
            }
            if ui.button("Close").clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
        if let Some(msg) = &self.saved_msg {
            ui.label(RichText::new(msg).small().color(grey()));
        }
    }
}

impl eframe::App for OverlayApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.opts.shutdown.store(true, Ordering::Relaxed);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.opts.shutdown.load(Ordering::Relaxed) {
            // The telemetry worker stopped: nothing left to show.
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // Copy out quickly; never hold the lock while painting.
        let snap = lock(&self.state).clone();
        let bg = Color32::from_black_alpha(self.opts.overlay.background_alpha);
        let frame = egui::Frame::none().fill(bg).rounding(8.0).inner_margin(8.0);
        let unlock = self.opts.unlock;
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            if unlock {
                self.unlock_controls(ctx, ui);
            }
            draw_hud(ui, &snap);
            ui.add_space(4.0);
            draw_trace(ui, &snap);
        });
        ctx.request_repaint_after(repaint_interval(snap.connected, self.opts.overlay.fps));
    }
}

fn draw_hud(ui: &mut egui::Ui, s: &LiveState) {
    ui.horizontal(|ui| {
        let (text, color) = match s.delta_s {
            Some(d) => (format!("{d:+.2}s"), if d <= 0.0 { green() } else { red() }),
            None => ("--.--s".to_string(), grey()),
        };
        ui.label(
            RichText::new(text)
                .monospace()
                .size(22.0)
                .strong()
                .color(color),
        );
        ui.add_space(6.0);

        if let Some(nz) = &s.next_zone {
            let (label, fill) = if nz.is_light {
                ("Brush", with_alpha(amber(), 70))
            } else {
                ("Next", with_alpha(red(), 80))
            };
            let text = format!(
                "{label}: G{} \u{b7} {:.0} km/h \u{b7} {:.0}m",
                nz.gear, nz.min_speed_kmh, nz.dist_m
            );
            egui::Frame::none()
                .fill(fill)
                .rounding(4.0)
                .inner_margin(egui::Margin::symmetric(6.0, 2.0))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(text)
                            .monospace()
                            .size(14.0)
                            .color(Color32::WHITE),
                    );
                });
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut right = s.status.clone();
            if let Some(d) = s.last_lap_delta_s {
                right = format!("last {d:+.2}s  {right}");
            }
            ui.label(RichText::new(right).small().color(grey()));
        });
    });
    let radio = s.radio.as_deref().unwrap_or("");
    ui.label(
        RichText::new(format!("RADIO  {radio}"))
            .size(13.0)
            .color(amber()),
    );
}

fn draw_trace(ui: &mut egui::Ui, s: &LiveState) {
    let size = ui.available_size();
    if size.x < 20.0 || size.y < 20.0 {
        return;
    }
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0_f32, Color32::from_white_alpha(30)),
    );
    for f in [0.25f32, 0.5, 0.75] {
        let y = rect.bottom() - f * rect.height();
        painter.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(1.0_f32, Color32::from_white_alpha(14)),
        );
    }

    // X axis: lap distance covering the last `trace_seconds` of driving + 15% look-ahead.
    let now = s.pos;
    let min_span = if s.track_length_m > 0.0 {
        150.0 / s.track_length_m
    } else {
        0.03
    };
    let oldest = s.trace.front().map(|p| p.pos).unwrap_or(now);
    let x0 = oldest.min(now - min_span);
    let x1 = now + (now - x0) * 0.15;
    let span = (x1 - x0).max(1e-9);
    let to_x = |p: f64| rect.left() + ((p - x0) / span) as f32 * rect.width();
    let to_y = |v: f32| rect.bottom() - 2.0 - v.clamp(0.0, 1.05) * (rect.height() - 4.0);

    // Braking-zone markers.
    for z in s.zones.iter() {
        let base = x0.floor();
        for k in 0..3 {
            let p = base + k as f64 + z.start_pct;
            if p >= x0 && p <= x1 {
                let x = to_x(p);
                let c = if z.is_light { amber() } else { red() };
                painter.line_segment(
                    [pos2(x, rect.top()), pos2(x, rect.bottom())],
                    Stroke::new(1.0_f32, with_alpha(c, 50)),
                );
                painter.text(
                    pos2(x + 2.0, rect.top() + 2.0),
                    Align2::LEFT_TOP,
                    format!("G{}", z.target_gear),
                    FontId::monospace(10.0),
                    with_alpha(c, 200),
                );
            }
        }
    }

    // Reference lap: translucent dashed brake / throttle / speed.
    if let Some(r) = &s.reference {
        let n = 200;
        let max_speed = r.max_speed_kmh.max(50.0);
        let mut brake = Vec::with_capacity(n + 1);
        let mut throttle = Vec::with_capacity(n + 1);
        let mut speed = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let p = x0 + span * i as f64 / n as f64;
            let rp = r.at(p);
            let x = to_x(p);
            brake.push(pos2(x, to_y(rp.brake)));
            throttle.push(pos2(x, to_y(rp.throttle)));
            speed.push(pos2(x, to_y(rp.speed_kmh / max_speed)));
        }
        painter.extend(Shape::dashed_line(
            &speed,
            Stroke::new(1.5_f32, with_alpha(cyan(), 150)),
            6.0,
            4.0,
        ));
        painter.extend(Shape::dashed_line(
            &throttle,
            Stroke::new(1.5_f32, with_alpha(green(), 120)),
            6.0,
            4.0,
        ));
        painter.extend(Shape::dashed_line(
            &brake,
            Stroke::new(1.5_f32, with_alpha(red(), 140)),
            6.0,
            4.0,
        ));
    }

    // Driver: solid bright brake / throttle.
    let line = |f: fn(&TracePoint) -> f32| -> Vec<egui::Pos2> {
        s.trace
            .iter()
            .map(|p| pos2(to_x(p.pos), to_y(f(p))))
            .collect()
    };
    painter.add(Shape::line(
        line(|p| p.throttle),
        Stroke::new(2.2_f32, green()),
    ));
    painter.add(Shape::line(line(|p| p.brake), Stroke::new(2.2_f32, red())));

    // "Now" cursor.
    let xn = to_x(now);
    painter.line_segment(
        [pos2(xn, rect.top()), pos2(xn, rect.bottom())],
        Stroke::new(1.0_f32, Color32::from_white_alpha(140)),
    );
    painter.text(
        pos2(rect.left() + 4.0, rect.bottom() - 4.0),
        Align2::LEFT_BOTTOM,
        format!("REF dashed  YOU solid  {:.0} km/h", s.speed_kmh),
        FontId::monospace(10.0),
        grey(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(pos: f64, t: f64) -> TracePoint {
        TracePoint {
            pos,
            t,
            ..Default::default()
        }
    }

    #[test]
    fn trace_keeps_only_the_rolling_window() {
        let mut s = LiveState::default();
        for k in 0..(60 * 10) {
            let t = k as f64 / 60.0;
            s.push_trace(pt(t * 0.01, t));
        }
        let span = s.trace.back().unwrap().t - s.trace.front().unwrap().t;
        assert!(span <= 7.0 + 1e-9 && span > 6.9, "{span}");
        assert!((s.pos - s.trace.back().unwrap().pos).abs() < 1e-12);
    }

    #[test]
    fn trace_clears_on_reset_or_teleport() {
        let mut s = LiveState::default();
        s.push_trace(pt(3.50, 1.0));
        s.push_trace(pt(3.51, 1.1));
        s.push_trace(pt(3.20, 1.2)); // towed backwards
        assert_eq!(s.trace.len(), 1);
        s.push_trace(pt(3.90, 1.3)); // teleport forward
        assert_eq!(s.trace.len(), 1);
        // Crossing the line is continuous (pos keeps increasing).
        s.push_trace(pt(3.999, 1.4));
        s.push_trace(pt(4.001, 1.5));
        assert_eq!(s.trace.len(), 3);
    }

    #[test]
    fn idle_overlay_repaints_slowly() {
        assert_eq!(repaint_interval(false, 60), Duration::from_millis(250));
        assert_eq!(repaint_interval(true, 60), Duration::from_millis(16));
        assert_eq!(repaint_interval(true, 0), Duration::from_millis(1000));
    }
}
