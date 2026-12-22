//! Always-on-top overlay (eframe/egui) with a rolling distance-aligned dual trace
//! (reference vs. live): brake/throttle on top, steering angle below, plus a HUD strip.
//!
//! Visibility over iRacing on Windows: eframe's transparent + passthrough window does not
//! composite over a DX11 game, so the window is a plain SOLID OpenGL surface (#0D1117)
//! and translucency, click-through and top-most are applied with Win32 directly on the
//! HWND (`WS_EX_LAYERED` + `SetLayeredWindowAttributes(LWA_ALPHA)`, `WS_EX_TRANSPARENT`,
//! `SetWindowPos(HWND_TOPMOST)` re-asserted every second). iRacing must run in
//! Borderless Windowed mode.
//!
//! The overlay only *reads* `LiveState`; the 60 Hz telemetry/beep loop runs on its own
//! thread and never waits for rendering.

use crate::beeps::{steps_for, BeepMark};
use crate::config::{Config, OverlayConfig};
use crate::telemetry::{CueKind, RefLookup};
use eframe::egui::{
    self, pos2, text::LayoutJob, Align, Align2, Color32, FontId, Layout, Rect, RichText, Sense,
    Shape, Stroke,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

/// Window title (also used to find our own HWND on Windows).
pub const WINDOW_TITLE: &str = "iRacing Coach";
/// Solid overlay background #0D1117.
pub const BG_RGB: [u8; 3] = [0x0D, 0x11, 0x17];
/// How often the Win32 top-most / layered styles are re-asserted.
#[cfg(windows)]
const WIN32_REFRESH: Duration = Duration::from_secs(1);

/// One point of the driver's live trace.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TracePoint {
    /// Continuous lap position: completed laps + LapDistPct (never wraps).
    pub pos: f64,
    /// Session time (s).
    pub t: f64,
    pub brake: f32,
    pub throttle: f32,
    /// Steering wheel angle (degrees).
    pub steer_deg: f32,
    pub speed_kmh: f32,
    /// ABS working at this point.
    pub abs: bool,
}

/// HUD badge for the next cue: "T5 BRAKE · G3 · 140m".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NextCueHud {
    pub turn: usize,
    pub kind: CueKind,
    pub gear: i32,
    pub dist_m: f64,
    /// Reference-lap seconds to the cue point.
    pub time_s: f64,
}

impl NextCueHud {
    pub fn text(&self) -> String {
        format!(
            "T{} {} \u{b7} G{} \u{b7} {:.0}m",
            self.turn,
            self.kind.label(),
            self.gear,
            self.dist_m
        )
    }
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
    /// The corner just driven and the time won (negative) or lost in it.
    pub corner: Option<(usize, f64)>,
    pub next_cue: Option<NextCueHud>,
    pub radio: Option<String>,
    pub last_cue: Option<String>,
    pub trace: VecDeque<TracePoint>,
    pub trace_seconds: f64,
    pub reference: Option<Arc<RefLookup>>,
    /// Where each beat sounds on the reference lap (LapDistPct).
    pub beep_plan: Arc<Vec<BeepMark>>,
    /// Beats that sounded within the trace, at the driver's position.
    pub beeps: VecDeque<BeepMark>,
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
            corner: None,
            next_cue: None,
            radio: None,
            last_cue: None,
            trace: VecDeque::with_capacity(512),
            trace_seconds: 7.0,
            reference: None,
            beep_plan: Arc::new(Vec::new()),
            beeps: VecDeque::new(),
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
                self.beeps.clear();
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
        let oldest = self.trace.front().map_or(p.pos, |f| f.pos);
        while self.beeps.front().is_some_and(|b| b.pos < oldest) {
            self.beeps.pop_front();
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
fn purple() -> Color32 {
    Color32::from_rgb(190, 130, 255)
}
fn sky() -> Color32 {
    Color32::from_rgb(120, 170, 255)
}
fn bg() -> Color32 {
    Color32::from_rgb(BG_RGB[0], BG_RGB[1], BG_RGB[2])
}
fn cue_color(kind: CueKind) -> Color32 {
    match kind {
        CueKind::Brake => red(),
        CueKind::Brush => amber(),
        CueKind::Lift => sky(),
    }
}

/// Steering trace half-range in degrees: +-90 deg, widened (up to +-540) to fit the
/// reference lap's / driver's largest angle so a hairpin never clips.
pub fn steer_scale_deg(ref_max_abs: Option<f32>, trace_max_abs: f32) -> f32 {
    let m = ref_max_abs.unwrap_or(0.0).max(trace_max_abs);
    if m.is_finite() {
        (m * 1.1).clamp(90.0, 540.0)
    } else {
        90.0
    }
}

/// Win32 window-level translucency, click-through and top-most for the overlay HWND.
#[cfg(windows)]
mod win32 {
    use std::{io, ptr};
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowExW, GetWindowThreadProcessId, SetLayeredWindowAttributes, SetWindowPos,
        GWL_EXSTYLE, HWND_TOPMOST, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT,
    };
    #[cfg(target_pointer_width = "64")]
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW as get_window_long, SetWindowLongPtrW as set_window_long,
    };
    #[cfg(target_pointer_width = "32")]
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW as get_window_long, SetWindowLongW as set_window_long,
    };

    pub fn find_own_window(title: &str) -> anyhow::Result<HWND> {
        let wide: Vec<u16> = title.encode_utf16().chain([0]).collect();
        // SAFETY: the title is NUL-terminated and pid is a valid out pointer.
        unsafe {
            // The main window, or another overlay, can have the same title.
            let mut hwnd = ptr::null_mut();
            loop {
                hwnd = FindWindowExW(ptr::null_mut(), hwnd, ptr::null(), wide.as_ptr());
                anyhow::ensure!(!hwnd.is_null(), "could not find the overlay window");
                let mut pid = 0;
                if GetWindowThreadProcessId(hwnd, &mut pid) != 0 && pid == GetCurrentProcessId() {
                    return Ok(hwnd);
                }
            }
        }
    }

    pub fn apply(hwnd: HWND, alpha: u8, locked: bool, raise: bool) -> anyhow::Result<()> {
        let locked_styles = WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
        // SAFETY: all calls run on the GUI thread while eframe owns this window.
        unsafe {
            SetLastError(0);
            let current = get_window_long(hwnd, GWL_EXSTYLE) as u32;
            anyhow::ensure!(
                current != 0 || GetLastError() == 0,
                "reading overlay window style: {}",
                io::Error::last_os_error()
            );
            let desired =
                (current | WS_EX_LAYERED) & !locked_styles | if locked { locked_styles } else { 0 };
            if desired != current {
                SetLastError(0);
                anyhow::ensure!(
                    set_window_long(hwnd, GWL_EXSTYLE, desired as _) != 0 || GetLastError() == 0,
                    "setting overlay window style: {}",
                    io::Error::last_os_error()
                );
            }
            if desired != current || raise {
                anyhow::ensure!(
                    SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) != 0,
                    "setting overlay opacity: {}",
                    io::Error::last_os_error()
                );
                // HWND_TOPMOST sets WS_EX_TOPMOST through the window manager.
                anyhow::ensure!(
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED
                    ) != 0,
                    "raising overlay window: {}",
                    io::Error::last_os_error()
                );
            }
        }
        Ok(())
    }
}
fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

pub fn run_overlay(state: SharedState, opts: OverlayOptions) -> anyhow::Result<()> {
    let o = &opts.overlay;
    // Use a solid GL surface with whole-window alpha applied by Windows.
    let viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size([o.width, o.height])
        .with_position([o.x, o.y])
        .with_transparent(false)
        .with_decorations(false)
        .with_always_on_top()
        .with_active(opts.unlock)
        // Keep winit's click-through styles when it first shows the HWND.
        .with_mouse_passthrough(!opts.unlock)
        .with_resizable(opts.unlock)
        .with_taskbar(opts.unlock || !cfg!(windows));
    let native = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "iracing-coach",
        native,
        Box::new(move |_| {
            // eframe creates the HWND hidden and shows it after the first frame.
            #[cfg(windows)]
            let hwnd = {
                let hwnd = win32::find_own_window(WINDOW_TITLE)?;
                win32::apply(
                    hwnd,
                    opts.overlay.background_alpha.clamp(120, 255),
                    !opts.unlock,
                    true,
                )?;
                hwnd
            };
            Ok(Box::new(OverlayApp {
                state,
                opts,
                saved_msg: None,
                #[cfg(windows)]
                hwnd,
                #[cfg(windows)]
                last_win32: None,
                #[cfg(windows)]
                win32_failed: false,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("overlay window failed: {e}"))
}

struct OverlayApp {
    state: SharedState,
    opts: OverlayOptions,
    saved_msg: Option<String>,
    #[cfg(windows)]
    hwnd: windows_sys::Win32::Foundation::HWND,
    #[cfg(windows)]
    last_win32: Option<Instant>,
    #[cfg(windows)]
    win32_failed: bool,
}

impl OverlayApp {
    #[cfg(windows)]
    fn keep_on_top(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let raise = self
            .last_win32
            .is_none_or(|t| now.duration_since(t) >= WIN32_REFRESH);
        if self.last_win32.is_none() {
            // winit reapplies its own styles when showing the first frame.
            ctx.request_repaint();
        }
        let alpha = self.opts.overlay.background_alpha.clamp(120, 255);
        // Tried again on the next frame. Closing the overlay would end the beeps too.
        let applied = win32::apply(self.hwnd, alpha, !self.opts.unlock, raise);
        if let (Err(err), false) = (&applied, self.win32_failed) {
            eprintln!("[overlay] {err:#}");
        }
        self.win32_failed = applied.is_err();
        if raise {
            self.last_win32 = Some(now);
        }
    }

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
        bg().to_normalized_gamma_f32()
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
        #[cfg(windows)]
        self.keep_on_top(ctx);
        // Copy out quickly; never hold the lock while painting.
        let snap = lock(&self.state).clone();
        let frame = egui::Frame::NONE.fill(bg()).inner_margin(6.0);
        let unlock = self.opts.unlock;
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            if unlock {
                self.unlock_controls(ctx, ui);
            }
            draw_overlay(ui, &snap, self.opts.overlay.show_reference);
        });
        ctx.request_repaint_after(repaint_interval(snap.connected, self.opts.overlay.fps));
    }
}

/// Everything in the overlay window.
fn draw_overlay(ui: &mut egui::Ui, s: &LiveState, show_reference: bool) {
    if !s.connected {
        ui.centered_and_justified(|ui| {
            let status = RichText::new(&s.status).size(16.0).color(grey());
            ui.add(egui::Label::new(status).truncate());
        });
        return;
    }
    draw_hud(ui, s);
    // A radio call gets its own rows, so the next cue stays where it is.
    if let Some(radio) = s.radio.as_deref() {
        let font = FontId::proportional(15.0);
        let mut job = LayoutJob::simple(radio.into(), font, amber(), ui.available_width());
        job.wrap.max_rows = 2;
        ui.label(job);
    }
    ui.add_space(2.0);
    // Without a reference lap there are no beeps to leave room for.
    draw_trace(ui, s, show_reference && s.reference.is_some());
}

fn draw_hud(ui: &mut egui::Ui, s: &LiveState) {
    ui.horizontal(|ui| {
        if s.reference.is_none() {
            // Why there are no cues and no delta.
            ui.set_height(28.0);
            let status = RichText::new(&s.status).size(14.0).color(grey());
            ui.add(egui::Label::new(status).truncate());
            return;
        }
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

        if let Some(nc) = &s.next_cue {
            // Filled from the first beat of the countdown.
            let (fill, text) = if nc.time_s <= steps_for(nc.kind)[0].0 {
                (cue_color(nc.kind), Color32::BLACK)
            } else {
                (Color32::from_rgb(0x24, 0x2B, 0x34), Color32::from_gray(235))
            };
            egui::Frame::NONE
                .fill(fill)
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.label(RichText::new(nc.text()).monospace().size(15.0).color(text));
                });
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some((turn, d)) = s.corner {
                ui.label(
                    RichText::new(format!("T{turn} {d:+.2}s"))
                        .monospace()
                        .size(14.0)
                        .color(if d <= 0.0 { green() } else { red() }),
                );
            }
            if let Some(d) = s.last_lap_delta_s {
                let last = RichText::new(format!("last lap {d:+.2}s")).size(12.0);
                ui.add(egui::Label::new(last.color(grey())).truncate());
            }
        });
    });
}

fn draw_trace(ui: &mut egui::Ui, s: &LiveState, show_reference: bool) {
    let size = ui.available_size();
    if size.x < 20.0 || size.y < 40.0 {
        return;
    }
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    // Brake/throttle on top (60%), steering below (40%).
    let split = rect.top() + rect.height() * 0.6;
    let pedals = Rect::from_min_max(rect.min, pos2(rect.right(), split - 2.0));
    // Pedal traces sit below a lane for the beep marks.
    let lane = if show_reference { BEEP_LANE } else { 0.0 };
    let plot = Rect::from_min_max(pos2(pedals.left(), pedals.top() + lane), pedals.max);
    let steer = Rect::from_min_max(pos2(rect.left(), split + 2.0), rect.max);
    for r in [pedals, steer] {
        painter.rect_stroke(
            r,
            4.0,
            Stroke::new(1.0_f32, Color32::from_white_alpha(30)),
            egui::StrokeKind::Middle,
        );
    }
    for f in [0.25f32, 0.5, 0.75] {
        let y = plot.bottom() - f * plot.height();
        painter.line_segment(
            [pos2(pedals.left(), y), pos2(pedals.right(), y)],
            Stroke::new(1.0_f32, Color32::from_white_alpha(14)),
        );
    }
    // Steering 0 deg center line.
    painter.line_segment(
        [
            pos2(steer.left(), steer.center().y),
            pos2(steer.right(), steer.center().y),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(40)),
    );

    // X axis: lap distance covering the last `trace_seconds` of driving, plus a look-ahead
    // long enough to see the next countdown coming when the reference is shown.
    let now = s.pos;
    let min_span = if s.track_length_m > 0.0 {
        150.0 / s.track_length_m
    } else {
        0.03
    };
    let oldest = s.trace.front().map(|p| p.pos).unwrap_or(now);
    let x0 = oldest.min(now - min_span);
    let x1 = now + (now - x0) * if show_reference { 0.5 } else { 0.15 };
    let span = (x1 - x0).max(1e-9);
    let to_x = |p: f64| rect.left() + ((p - x0) / span) as f32 * rect.width();
    let to_y = |v: f32| plot.bottom() - 2.0 - v.clamp(0.0, 1.05) * (plot.height() - 4.0);
    let trace_max = s
        .trace
        .iter()
        .map(|p| p.steer_deg.abs())
        .filter(|v| v.is_finite())
        .fold(0.0f32, f32::max);
    let scale = steer_scale_deg(s.reference.as_ref().map(|r| r.max_abs_steer_deg), trace_max);
    painter.text(
        steer.left_top() + egui::vec2(5.0, 3.0),
        Align2::LEFT_TOP,
        format!("±{scale:.0}°"),
        FontId::proportional(11.0),
        Color32::from_white_alpha(150),
    );
    let half = steer.height() / 2.0 - 2.0;
    let to_ys = |deg: f32| {
        let v = if deg.is_finite() { deg / scale } else { 0.0 };
        steer.center().y - v.clamp(-1.0, 1.0) * half
    };

    // "Now", behind the marks and traces.
    let xn = to_x(now);
    painter.line_segment(
        [pos2(xn, rect.top()), pos2(xn, rect.bottom())],
        Stroke::new(1.0_f32, Color32::from_white_alpha(140)),
    );
    if show_reference {
        draw_beeps(&painter, s, pedals, rect, x0, x1, &to_x);
    }

    // Reference lap: translucent dashed speed / throttle / brake / steering.
    if let Some(r) = s.reference.as_ref().filter(|_| show_reference) {
        let n = 200;
        let max_speed = r.max_speed_kmh.max(50.0);
        let mut brake = Vec::with_capacity(n + 1);
        let mut throttle = Vec::with_capacity(n + 1);
        let mut speed = Vec::with_capacity(n + 1);
        let mut steering = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let p = x0 + span * i as f64 / n as f64;
            let rp = r.at(p);
            let x = to_x(p);
            brake.push(pos2(x, to_y(rp.brake)));
            throttle.push(pos2(x, to_y(rp.throttle)));
            speed.push(pos2(x, to_y(rp.speed_kmh / max_speed)));
            steering.push(pos2(x, to_ys(rp.steer_deg)));
        }
        painter.extend(Shape::dashed_line(
            &speed,
            Stroke::new(1.2_f32, Color32::from_white_alpha(70)),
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
        painter.extend(Shape::dashed_line(
            &steering,
            Stroke::new(1.6_f32, with_alpha(purple(), 150)),
            6.0,
            4.0,
        ));
    }

    // Driver: solid bright brake / throttle / steering.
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
    let trace: Vec<&TracePoint> = s.trace.iter().collect();
    for run in trace.chunk_by(|a, b| a.abs == b.abs).filter(|r| r[0].abs) {
        let pts = run.iter().map(|p| pos2(to_x(p.pos), to_y(p.brake)));
        painter.add(Shape::line(pts.collect(), Stroke::new(3.0_f32, amber())));
    }
    let steer_line: Vec<egui::Pos2> = s
        .trace
        .iter()
        .map(|p| pos2(to_x(p.pos), to_ys(p.steer_deg)))
        .collect();
    painter.add(Shape::line(steer_line, Stroke::new(2.2_f32, cyan())));
}

/// Height of the beep-mark lane above the pedal traces.
const BEEP_LANE: f32 = 18.0;

/// Countdown beats: where the reference hears each one (tick, plus a line through both
/// panels for the final BRAKE / LIFT) and where they sounded for you (dot). A dot on its
/// tick means the beep came exactly where the reference lap puts it.
fn draw_beeps(
    painter: &egui::Painter,
    s: &LiveState,
    pedals: Rect,
    rect: Rect,
    x0: f64,
    x1: f64,
    to_x: &dyn Fn(f64) -> f32,
) {
    let row = pedals.top() + BEEP_LANE / 2.0;
    let base = x0.floor();
    for b in s.beep_plan.iter() {
        for lap in 0..3 {
            let p = base + lap as f64 + b.pos;
            if p < x0 || p > x1 {
                continue;
            }
            let (x, col) = (to_x(p), cue_color(b.kind));
            if b.last {
                painter.line_segment(
                    [pos2(x, rect.top()), pos2(x, rect.bottom())],
                    Stroke::new(1.0_f32, with_alpha(col, 60)),
                );
                let name = format!("T{} G{}", b.turn, b.gear);
                let text = painter.layout_no_wrap(name, FontId::monospace(11.0), col);
                let at = Align2::LEFT_CENTER.anchor_size(pos2(x + 9.0, row), text.size());
                // It scrolls in from the right: shown once it fits.
                if at.right() < rect.right() {
                    painter.rect_filled(at.expand2(egui::vec2(2.0, 0.0)), 0.0, bg());
                    painter.galley(at.min, text, col);
                }
            }
            painter.line_segment(
                [pos2(x, row - 5.0), pos2(x, row + 5.0)],
                Stroke::new(1.5_f32, with_alpha(col, 170)),
            );
        }
    }
    for b in &s.beeps {
        let r = if b.last { 4.0 } else { 3.0 };
        painter.circle_filled(pos2(to_x(b.pos), row), r, cue_color(b.kind));
    }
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
    fn trace_carries_steering() {
        let mut s = LiveState::default();
        s.push_trace(TracePoint {
            pos: 1.0,
            t: 0.0,
            steer_deg: -42.5,
            ..Default::default()
        });
        assert_eq!(s.trace.back().unwrap().steer_deg, -42.5);
    }

    #[test]
    fn steering_scale_is_90_or_fits_the_lap() {
        assert_eq!(steer_scale_deg(None, 0.0), 90.0);
        assert_eq!(steer_scale_deg(Some(40.0), 30.0), 90.0);
        assert!((steer_scale_deg(Some(200.0), 30.0) - 220.0).abs() < 1e-3);
        assert!((steer_scale_deg(None, 300.0) - 330.0).abs() < 1e-3);
        assert_eq!(steer_scale_deg(Some(5000.0), 0.0), 540.0);
        assert_eq!(steer_scale_deg(Some(f32::NAN), 0.0), 90.0);
    }

    #[test]
    fn next_cue_badge_names_the_turn_without_zone_or_speed() {
        let hud = NextCueHud {
            turn: 5,
            kind: CueKind::Lift,
            gear: 4,
            dist_m: 140.4,
            time_s: 2.0,
        };
        let t = hud.text();
        assert_eq!(t, "T5 LIFT \u{b7} G4 \u{b7} 140m");
        assert!(!t.to_lowercase().contains("zone") && !t.contains("km/h"));
    }

    #[test]
    fn idle_overlay_repaints_slowly() {
        assert_eq!(repaint_interval(false, 60), Duration::from_millis(250));
        assert_eq!(repaint_interval(true, 60), Duration::from_millis(16));
        assert_eq!(repaint_interval(true, 0), Duration::from_millis(1000));
    }
}
