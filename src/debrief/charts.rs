//! The stack of distance charts: lap A against lap B, all zoomed and scrubbed together.

use eframe::egui::{self, Color32, RichText};
use egui_plot::{
    GridInput, GridMark, HLine, Line, Plot, PlotBounds, PlotPoint, PlotPoints, Points, VLine,
};

use crate::debrief::ibt::format_lap_time;
use crate::debrief::ibt::types::{
    CornerSegment, DebriefAnalysis, LapSummary, ResampledLap, StintEnvelope, G61_LAP,
};
use crate::theme::*;

/// The same for every chart, so a spot on the track is at the same x in all of them.
const Y_AXIS_WIDTH: f32 = 62.0;
/// From here on (after the axis) a title leaves room for the values.
const VALUES_X: f32 = 150.0;
/// What a chart needs on top of its plot's height.
pub(super) const TITLE_H: f32 = 27.0;
/// The lap times' plot, as low as it gets.
pub(super) const LAP_TIMES_H: f32 = 72.0;
/// The shown corner's stretch.
const FOCUS: Color32 = Color32::from_rgb(0x12, 0x1D, 0x2B);
const A_WIDTH: f32 = 1.5;
const B_WIDTH: f32 = 1.8;

/// How a chart scales its y axis.
pub(super) enum Y {
    Range([f64; 2]),
    /// Symmetric around zero: at least this, more when the visible stretch needs it.
    AroundZero(f64),
    /// What the visible stretch spans together with zero, at least this much.
    WithZero(f64),
}

type Marks = fn(GridInput) -> Vec<GridMark>;

pub(super) struct Charts<'a> {
    pub link: egui::Id,
    /// Distance range (m) to zoom to in this frame.
    pub set_bounds: Option<[f64; 2]>,
    pub track_len: f64,
    pub a: &'a ResampledLap,
    /// `None` when B is missing or the same lap as A.
    pub b: Option<&'a ResampledLap>,
    pub cursor_m: Option<f64>,
    pub hovered_m: Option<f64>,
    /// Whether the pointer over a chart moves the cursor.
    pub follow_pointer: bool,
    /// A stretch (m) to shade.
    pub focus: Option<[f64; 2]>,
    /// The stretch (m) the charts ended up showing.
    pub view: Option<[f64; 2]>,
    /// Where the turns are (m), marked in every chart.
    pub turns: Vec<f64>,
    /// Stretches every plot's height.
    pub scale: f32,
}

impl Charts<'_> {
    fn x(&self, bin: usize, bins: usize) -> f64 {
        bin as f64 / (bins.max(2) - 1) as f64 * self.track_len
    }

    fn points(&self, values: &[f32]) -> PlotPoints<'static> {
        (0..values.len())
            .map(|b| [self.x(b, values.len()), f64::from(values[b])])
            .collect()
    }

    /// The value at the cursor.
    fn at_cursor(&self, values: &[f32]) -> Option<f32> {
        let pct = (self.cursor_m? / self.track_len).clamp(0.0, 1.0);
        let last = values.len().checked_sub(1)?;
        values.get((pct * last as f64).round() as usize).copied()
    }

    /// Both laps' text at the cursor, in their colours.
    fn both(
        &self,
        text: impl Fn(&Self, &ResampledLap) -> Option<String>,
    ) -> Vec<(String, Color32)> {
        [("A", Some(self.a), REF_BLUE), ("B", self.b, COMP_ORANGE)]
            .into_iter()
            .filter_map(|(tag, lap, color)| {
                // Padded, so B's values line up from chart to chart.
                Some((format!("{tag} {:<8}", text(self, lap?)?), color))
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    /// The chart's name with the values at the cursor and how to read it, then the plot.
    /// Returns what `draw` returned with the plot's final transform.
    fn plot<R>(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        (title, note): (&str, &str),
        height: f32,
        values: Vec<(String, Color32)>,
        marks: Option<Marks>,
        draw: impl FnOnce(&Self, &mut egui_plot::PlotUi) -> R,
    ) -> egui_plot::PlotResponse<R> {
        ui.horizontal(|ui| {
            ui.add_space(Y_AXIS_WIDTH);
            let name = ui.label(RichText::new(title).size(12.0).color(INK_COLOR));
            ui.add_space((VALUES_X - name.rect.width()).max(0.0));
            for (text, color) in values {
                ui.label(RichText::new(text).monospace().size(12.0).color(color));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(note).size(12.0).color(INK_MUTED));
            });
        });
        let mut plot = Plot::new(id.to_string())
            .height(height * self.scale)
            .link_axis(self.link, [true, false])
            .show_axes([false, true])
            .show_grid([false, true])
            .show_background(false)
            .custom_y_axes(vec![egui_plot::AxisHints::new_y()
                .min_thickness(Y_AXIS_WIDTH)
                .label_spacing(egui::Rangef::new(8.0, 14.0))
                .formatter(|m, _| format!("{}", (m.value * 1000.0).round() / 1000.0))])
            .grid_spacing(egui::Rangef::new(20.0, 700.0))
            .show_x(false)
            .show_y(false)
            .label_formatter(|_, _| String::new())
            .allow_boxed_zoom(false)
            .allow_drag(false)
            .allow_zoom([true, false])
            .allow_scroll([true, false])
            .allow_double_click_reset(false);
        if let Some(marks) = marks {
            plot = plot.y_grid_spacer(marks);
        }
        let out = ui
            .scope(|ui| {
                // Grid and axis labels take the text colour.
                ui.visuals_mut().widgets.noninteractive.fg_stroke.color = INK_MUTED;
                plot.show(ui, |plot_ui| {
                    plot_background(plot_ui);
                    // Below the lines; placed once the plot's scale is final.
                    let painter = plot_ui
                        .ctx()
                        .layer_painter(plot_ui.response().layer_id)
                        .with_clip_rect(plot_ui.response().interact_rect);
                    let focus = painter.add(egui::Shape::Noop);
                    for x in &self.turns {
                        plot_ui.vline(VLine::new(*x).color(BORDER_COLOR).width(1.0));
                    }
                    drag_select_zoom(plot_ui);
                    let drawn = draw(self, plot_ui);
                    if let Some(x) = self.cursor_m {
                        plot_ui.vline(VLine::new(x).color(INK_MUTED).width(1.0));
                    }
                    (drawn, painter, focus)
                })
            })
            .inner;
        let (drawn, painter, focus) = out.inner;
        let out = egui_plot::PlotResponse {
            inner: drawn,
            response: out.response,
            transform: out.transform,
            hovered_plot_item: out.hovered_plot_item,
        };
        if let Some(range) = self.focus {
            let x = range.map(|m| {
                let at = PlotPoint::new(m, 0.0);
                out.transform.position_from_point(&at).x
            });
            let band = egui::Rect::from_x_y_ranges(x[0]..=x[1], out.response.rect.y_range());
            painter.set(focus, egui::Shape::rect_filled(band, 0.0, FOCUS));
        }
        let shown = out.transform.bounds();
        self.view = Some([shown.min()[0], shown.max()[0]]);
        if let Some(p) = out.response.hover_pos().filter(|_| self.follow_pointer) {
            let x = out.transform.value_from_position(p).x;
            self.hovered_m = Some(x.clamp(0.0, self.track_len));
        }
        ui.add_space(4.0);
        out
    }

    fn fit(&self, plot_ui: &mut egui_plot::PlotUi, y: Y, laps: &[&[f32]]) {
        match y {
            Y::WithZero(floor) => {
                let [x0, x1] = visible_x(plot_ui, self.set_bounds);
                let (lo, hi) = laps
                    .iter()
                    .flat_map(|v| v.iter().enumerate().map(|(b, y)| (b, v.len(), y)))
                    .filter(|(b, n, y)| y.is_finite() && (x0..=x1).contains(&self.x(*b, *n)))
                    .fold((0.0, 0.0), |(lo, hi), (_, _, y)| {
                        (f64::min(lo, f64::from(*y)), f64::max(hi, f64::from(*y)))
                    });
                let pad = ((hi - lo) * 0.08).max((floor - (hi - lo)) / 2.0);
                fit_y_bounds(plot_ui, self.set_bounds, [lo - pad, hi + pad]);
                plot_ui.hline(HLine::new(0.0).color(BORDER_COLOR));
            }
            Y::Range(range) => fit_y_bounds(plot_ui, self.set_bounds, range),
            Y::AroundZero(floor) => {
                fit_symmetric_y(plot_ui, self.set_bounds, floor, |x0, x1| {
                    laps.iter()
                        .flat_map(|v| v.iter().enumerate().map(|(b, y)| (b, v.len(), y)))
                        .filter(|(b, n, _)| (x0..=x1).contains(&self.x(*b, *n)))
                        .map(|(_, _, y)| f64::from(y.abs()))
                        .filter(|y| y.is_finite())
                        .fold(0.0, f64::max)
                });
                plot_ui.hline(HLine::new(0.0).color(BORDER_COLOR));
            }
        }
    }

    /// One measurement of both laps. `get` gives nothing when a lap does not have it.
    #[allow(clippy::too_many_arguments)]
    pub fn channel(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        title: (&str, &str),
        height: f32,
        decimals: usize,
        y: Y,
        limit: Option<f64>,
        get: impl Fn(&ResampledLap) -> &[f32],
    ) {
        let values = self.both(|s, l| {
            let v = s.at_cursor(get(l))?;
            let share = limit.map_or(String::new(), |max| {
                format!(" ({:.0}%)", f64::from(v.abs()) / max * 100.0)
            });
            Some(format!("{}{share}", signed(v, decimals)))
        });
        let marks: Option<Marks> = matches!(y, Y::AroundZero(_)).then_some(symmetric_marks);
        self.plot(ui, id, title, height, values, marks, |s, plot_ui| {
            let a = get(s.a);
            let b = s.b.map_or(&[][..], &get);
            s.fit(plot_ui, y, &[a, b]);
            for y in limit.iter().flat_map(|l| [*l, -l]) {
                plot_ui.hline(
                    HLine::new(y)
                        .color(BRAKE_RED.gamma_multiply(0.7))
                        .style(egui_plot::LineStyle::Dashed { length: 4.0 }),
                );
            }
            plot_ui.line(Line::new(s.points(a)).color(REF_BLUE).width(A_WIDTH));
            plot_ui.line(Line::new(s.points(b)).color(COMP_ORANGE).width(B_WIDTH));
        });
    }

    /// Throttle and brake: in one chart A is the shaded area and B the line, on their own both
    /// are lines in the colours of the laps.
    pub fn pedals(&mut self, ui: &mut egui::Ui, title: &str, throttle: bool, brake: bool) {
        let values = self.both(|s, l| {
            let pct = |v: &[f32]| s.at_cursor(v).map(|v| format!("{v:.0}"));
            match (throttle, brake) {
                (true, true) => Some(format!("{}/{}", pct(&l.throttle_pct)?, pct(&l.brake_pct)?)),
                (true, false) => pct(&l.throttle_pct),
                _ => pct(&l.brake_pct),
            }
        });
        let combined = throttle && brake;
        let abs = |l: &ResampledLap| l.abs_active.as_ref().is_some_and(|on| on.contains(&true));
        let key = if combined && self.b.is_some() {
            "A shaded, B line"
        } else if brake && !combined && (abs(self.a) || self.b.is_some_and(abs)) {
            "yellow: ABS on"
        } else {
            ""
        };
        let height = if combined { 112.0 } else { 72.0 };
        let id = format!("p_pedals_{throttle}_{brake}");
        self.plot(
            ui,
            &id,
            (title, key),
            height,
            values,
            Some(pct_marks),
            |s, plot_ui| {
                s.fit(plot_ui, Y::Range([-3.0, 104.0]), &[]);
                if !combined {
                    let laps = [(Some(s.a), REF_BLUE, A_WIDTH), (s.b, COMP_ORANGE, B_WIDTH)];
                    let laps = laps.map(|(l, color, width)| l.map(|l| (l, color, width)));
                    if brake {
                        for (lap, ..) in laps.into_iter().flatten() {
                            s.abs(plot_ui, lap, 6.0, ABS_AMBER.gamma_multiply(0.5));
                        }
                    }
                    for (lap, color, width) in laps.into_iter().flatten() {
                        let pct = if brake {
                            &lap.brake_pct
                        } else {
                            &lap.throttle_pct
                        };
                        plot_ui.line(Line::new(s.points(pct)).color(color).width(width));
                    }
                    return;
                }
                let shown = |l: &ResampledLap| {
                    [
                        (s.points(&l.throttle_pct), GAIN_GREEN),
                        (s.points(&l.brake_pct), BRAKE_RED),
                    ]
                };
                // Next to B, an outline of A would be one more line of the same colour.
                let outline = if s.b.is_some() { 0.0 } else { A_WIDTH };
                for (points, color) in shown(s.a) {
                    plot_ui.line(
                        Line::new(points)
                            .color(color)
                            .fill(0.0)
                            .fill_alpha(0.3)
                            .width(outline),
                    );
                }
                s.abs(plot_ui, s.a, 1.4, ABS_AMBER);
                let Some(b) = s.b else { return };
                for (points, color) in shown(b) {
                    plot_ui.line(Line::new(points).color(color).width(B_WIDTH));
                }
                s.abs(plot_ui, b, 2.8, ABS_AMBER);
            },
        );
    }

    /// The parts of the brake trace where ABS was working.
    fn abs(&self, plot_ui: &mut egui_plot::PlotUi, lap: &ResampledLap, width: f32, color: Color32) {
        let Some(on) = &lap.abs_active else { return };
        let mut from = 0;
        for run in on.chunk_by(|a, b| a == b) {
            let to = from + run.len();
            if run[0] {
                let points: PlotPoints = (from..(to + 1).min(lap.bins))
                    .map(|b| [self.x(b, lap.bins), f64::from(lap.brake_pct[b])])
                    .collect();
                plot_ui.line(Line::new(points).color(color).width(width));
            }
            from = to;
        }
    }

    /// Speed, over the range of your clean laps.
    pub fn speed(&mut self, ui: &mut egui::Ui, envelope: Option<&StintEnvelope>, laps: &str) {
        let values = self.both(|s, l| Some(format!("{:.0}", s.at_cursor(&l.speed_kph)?)));
        let note = envelope.map_or(String::new(), |_| format!("shaded: your {laps} laps"));
        let out = self.plot(
            ui,
            "p_speed",
            ("Speed (km/h)", &note),
            112.0,
            values,
            Some(round_marks),
            |s, plot_ui| {
                let [x0, x1] = visible_x(plot_ui, s.set_bounds);
                let range = s.speed_range(envelope, x0, x1);
                s.fit(plot_ui, Y::Range(range), &[]);
                let painter = plot_ui
                    .ctx()
                    .layer_painter(plot_ui.response().layer_id)
                    .with_clip_rect(plot_ui.response().interact_rect);
                // Below the lines; filled in once the plot's scale is final.
                let band = painter.add(egui::Shape::Noop);
                plot_ui.line(
                    Line::new(s.points(&s.a.speed_kph))
                        .color(REF_BLUE)
                        .width(A_WIDTH),
                );
                if let Some(b) = s.b {
                    plot_ui.line(
                        Line::new(s.points(&b.speed_kph))
                            .color(COMP_ORANGE)
                            .width(B_WIDTH),
                    );
                }
                (painter, band)
            },
        );
        if let Some(env) = envelope {
            let mut mesh = egui::Mesh::default();
            let color = INK_COLOR.gamma_multiply(0.2);
            for b in 0..env.bins {
                for v in [env.speed_min[b], env.speed_max[b]] {
                    let p = PlotPoint::new(self.x(b, env.bins), f64::from(v));
                    mesh.colored_vertex(out.transform.position_from_point(&p), color);
                }
                if b > 0 {
                    let i = 2 * b as u32;
                    mesh.add_triangle(i - 2, i - 1, i);
                    mesh.add_triangle(i - 1, i, i + 1);
                }
            }
            let (painter, band) = out.inner;
            painter.set(band, egui::Shape::mesh(mesh));
        }
    }

    /// The speeds from `x0` to `x1` (m) with some room around them, and one point beyond each
    /// end, where the lines leave the chart.
    fn speed_range(&self, envelope: Option<&StintEnvelope>, x0: f64, x1: f64) -> [f64; 2] {
        let mut channels = vec![&self.a.speed_kph];
        channels.extend(self.b.map(|b| &b.speed_kph));
        channels.extend(envelope.iter().flat_map(|e| [&e.speed_min, &e.speed_max]));
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for values in channels {
            let step = self.x(1, values.len());
            for (b, v) in values.iter().enumerate().filter(|(_, v)| v.is_finite()) {
                if (x0 - step..=x1 + step).contains(&self.x(b, values.len())) {
                    lo = lo.min(f64::from(*v));
                    hi = hi.max(f64::from(*v));
                }
            }
        }
        if lo > hi {
            return [40.0, 280.0];
        }
        let pad = ((hi - lo) * 0.06).max(5.0);
        [(lo - pad).max(0.0), hi + pad]
    }

    pub fn gear(&mut self, ui: &mut egui::Ui) {
        let a = held_gear(&self.a.gear);
        let b = self.b.map_or(Vec::new(), |b| held_gear(&b.gear));
        let top = a.iter().chain(&b).copied().fold(5.0, f32::max);
        let values = self.both(|s, l| {
            let v = if std::ptr::eq(l, s.a) { &a } else { &b };
            Some(format!("{:.0}", s.at_cursor(v)?))
        });
        self.plot(
            ui,
            "p_gear",
            ("Gear", ""),
            78.0,
            values,
            Some(gear_marks),
            |s, plot_ui| {
                s.fit(plot_ui, Y::Range([0.5, f64::from(top) + 0.5]), &[]);
                plot_ui.line(Line::new(s.points(&a)).color(REF_BLUE).width(A_WIDTH));
                plot_ui.line(Line::new(s.points(&b)).color(COMP_ORANGE).width(B_WIDTH));
            },
        );
    }

    /// One line around zero: how far lap B is from lap A at each point.
    #[allow(clippy::too_many_arguments)]
    pub fn difference(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        title: (&str, &str),
        decimals: usize,
        unit: &str,
        floor: f64,
        values: &[f32],
    ) {
        let text = self
            .at_cursor(values)
            .map(|v| (format!("{} {unit}", signed(v, decimals)), COMP_ORANGE));
        self.plot(
            ui,
            id,
            title,
            86.0,
            text.into_iter().collect(),
            Some(round_marks),
            |s, plot_ui| {
                s.fit(plot_ui, Y::WithZero(floor), &[values]);
                plot_ui.line(
                    Line::new(s.points(values))
                        .color(COMP_ORANGE)
                        .width(B_WIDTH),
                );
            },
        );
    }
}

/// With its sign, and a plain 0 for what rounds to nothing.
fn signed(v: f32, decimals: usize) -> String {
    let text = format!("{v:+.decimals$}");
    if text.contains(|c| ('1'..='9').contains(&c)) {
        text
    } else {
        text[1..].to_string()
    }
}

/// Between two gears the car is in neutral for a moment; the chart holds the last gear.
fn held_gear(gear: &[i8]) -> Vec<f32> {
    let mut last = gear.iter().copied().find(|g| *g > 0).unwrap_or(0);
    gear.iter()
        .map(|g| {
            if *g > 0 {
                last = *g;
            }
            f32::from(last)
        })
        .collect()
}

fn pct_marks(_: GridInput) -> Vec<GridMark> {
    [0.0, 50.0, 100.0]
        .map(|value| GridMark {
            value,
            step_size: 50.0,
        })
        .to_vec()
}

/// The widest round step that puts two values or more on the scale.
fn round_marks(input: GridInput) -> Vec<GridMark> {
    let (lo, hi) = input.bounds;
    let marks = |step: f64| {
        ((lo / step).ceil() as i32..=(hi / step).floor() as i32)
            .map(|n| GridMark {
                value: f64::from(n) * step,
                step_size: step,
            })
            .collect::<Vec<_>>()
    };
    let steps = [
        100.0, 50.0, 20.0, 10.0, 5.0, 2.0, 1.0, 0.5, 0.2, 0.1, 0.05, 0.02,
    ];
    steps
        .into_iter()
        .map(marks)
        .find(|m| m.len() >= 2)
        .unwrap_or_default()
}

fn gear_marks(input: GridInput) -> Vec<GridMark> {
    // Every second gear: the chart is too low for all of them.
    (1..=input.bounds.1.clamp(0.0, 20.0) as i32 / 2)
        .map(|g| g * 2)
        .map(|g| GridMark {
            value: f64::from(g),
            step_size: 2.0,
        })
        .collect()
}

/// Number and time (s) of your clean laps. One alone has nothing to be compared with.
pub(super) fn clean_laps(analysis: &DebriefAnalysis) -> Vec<[f64; 2]> {
    let own = |l: &&LapSummary| l.is_clean && l.lap_number != G61_LAP;
    let laps = analysis.laps.iter().filter(own);
    let laps = laps.map(|l| [f64::from(l.lap_number), l.lap_time_sec]);
    Some(laps.collect::<Vec<_>>())
        .filter(|laps| laps.len() > 1)
        .unwrap_or_default()
}

/// The stint's clean laps against the theoretical best.
pub(super) fn lap_times(
    ui: &mut egui::Ui,
    analysis: &DebriefAnalysis,
    theo: Option<f64>,
    scale: f32,
) {
    let laps = clean_laps(analysis);
    if laps.is_empty() {
        return;
    }
    ui.horizontal(|ui| {
        ui.add_space(Y_AXIS_WIDTH);
        ui.label(RichText::new("Clean lap times, dashed: theoretical best").size(12.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let all = analysis.clean_lap_count + analysis.excluded_lap_count;
            let mut text = format!("{} of {all} laps clean", analysis.clean_lap_count);
            if let Some(d) = analysis.pace_drift_sec_per_lap.filter(|d| d.abs() >= 0.005) {
                let sign = if d > 0.0 { "+" } else { "−" };
                text += &format!(", trend {sign}{:.2} s/lap", d.abs());
            }
            ui.label(RichText::new(text).size(12.0).color(INK_MUTED));
        });
    });
    ui.visuals_mut().widgets.noninteractive.fg_stroke.color = INK_MUTED;
    let out = Plot::new("plot_pace")
        .height(LAP_TIMES_H * scale.max(1.0))
        .show_background(false)
        .show_grid([false, true])
        .custom_y_axes(vec![egui_plot::AxisHints::new_y()
            .min_thickness(Y_AXIS_WIDTH)
            .label_spacing(egui::Rangef::new(8.0, 14.0))
            .formatter(|m, _| {
                let (min, sec) = ((m.value / 60.0).floor(), m.value.rem_euclid(60.0));
                format!("{min:.0}:{sec:04.1}")
            })])
        .custom_x_axes(vec![
            // The unused axis name takes a line of its own height.
            egui_plot::AxisHints::new_x()
                .label(RichText::new("").size(1.0))
                .label_spacing(egui::Rangef::new(20.0, 30.0)),
        ])
        .x_grid_spacer(lap_marks)
        .y_grid_spacer(time_marks)
        .grid_spacing(egui::Rangef::new(20.0, 700.0))
        .set_margin_fraction(egui::vec2(0.03, 0.15))
        .show_x(false)
        .show_y(false)
        .label_formatter(|_, _| String::new())
        .allow_boxed_zoom(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .show(ui, |plot_ui| {
            plot_background(plot_ui);
            if let Some(theo) = theo {
                plot_ui.hline(
                    HLine::new(theo)
                        .color(GAIN_GREEN)
                        .style(egui_plot::LineStyle::Dashed { length: 6.0 }),
                );
            }
            // No line across laps that are left out.
            for run in laps.chunk_by(|a, b| b[0] - a[0] < 1.5) {
                plot_ui.line(Line::new(run.to_vec()).color(INK_MUTED).width(1.5));
            }
            plot_ui.points(Points::new(laps.clone()).color(INK_COLOR).radius(3.5));
        });
    if let Some(p) = out.response.hover_pos() {
        let x = out.transform.value_from_position(p).x;
        let away = |l: &&[f64; 2]| (l[0] - x).abs();
        if let Some([lap, sec]) = laps.iter().min_by(|a, b| away(a).total_cmp(&away(b))) {
            let time = format_lap_time(Some(*sec));
            out.response
                .on_hover_text_at_pointer(format!("Lap {lap:.0}  {time}"));
        }
    }
}

/// Painted here because `Plot` would paint it over anything a chart puts below its lines.
fn plot_background(plot_ui: &egui_plot::PlotUi) {
    let r = plot_ui.response();
    let painter = plot_ui.ctx().layer_painter(r.layer_id);
    painter.with_clip_rect(r.interact_rect).rect(
        r.rect,
        2.0,
        Color32::from_rgb(0x09, 0x0B, 0x0D),
        egui::Stroke::new(1.0, BORDER_COLOR),
        egui::StrokeKind::Inside,
    );
}

/// Up to three round times.
fn time_marks(input: GridInput) -> Vec<GridMark> {
    let (from, to) = input.bounds;
    let steps = [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 60.0];
    let Some(step) = steps.into_iter().find(|s| (to - from) / s <= 3.0) else {
        return Vec::new();
    };
    ((from / step).ceil() as i64..=(to / step).floor() as i64)
        .map(|i| GridMark {
            value: i as f64 * step,
            step_size: step,
        })
        .collect()
}

/// Whole laps, at most about twenty labels.
fn lap_marks(input: GridInput) -> Vec<GridMark> {
    let (from, to) = (input.bounds.0.ceil() as i64, input.bounds.1.floor() as i64);
    let step = ((to - from) / 20 + 1).max(1);
    (from..=to)
        .filter(|lap| *lap >= 0 && lap % step == 0)
        .map(|lap| GridMark {
            value: lap as f64,
            step_size: step as f64,
        })
        .collect()
}

/// The distance scale below the charts, moving and zooming with them.
pub(super) fn distance_axis(
    ui: &mut egui::Ui,
    link_group: egui::Id,
    set_bounds: Option<[f64; 2]>,
    track_len: f64,
) {
    Plot::new("p_distance")
        .height(16.0)
        .link_axis(link_group, [true, false])
        .show_axes([false, true])
        .y_axis_min_width(Y_AXIS_WIDTH)
        .y_axis_formatter(|_, _| String::new())
        .show_grid(false)
        .show_background(false)
        .show_x(false)
        .show_y(false)
        .allow_boxed_zoom(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_double_click_reset(false)
        .show(ui, |plot_ui| {
            if let Some([x0, x1]) = set_bounds {
                plot_ui.set_plot_bounds(PlotBounds::from_min_max([x0, 0.0], [x1, 1.0]));
            }
            let bounds = plot_ui.plot_bounds();
            let (from, to) = (bounds.min()[0].max(0.0), bounds.max()[0].min(track_len));
            let steps = [
                10.0, 20.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0,
            ];
            let Some(step) = steps.into_iter().find(|s| (to - from) / s <= 10.0) else {
                return;
            };
            let half = 22.0 * plot_ui.transform().dvalue_dpos()[0];
            for i in (from / step).ceil() as i64..=(to / step).floor() as i64 {
                let x = i as f64 * step;
                // Not cut off at the edges.
                if x - half < bounds.min()[0] || x + half > bounds.max()[0] {
                    continue;
                }
                let text = RichText::new(format!("{x:.0} m")).size(11.0);
                plot_ui.text(egui_plot::Text::new(PlotPoint::new(x, 0.5), text).color(INK_MUTED));
            }
        });
}

/// Turn names above the charts, moving and zooming with them.
pub(super) fn plot_turn_labels(
    ui: &mut egui::Ui,
    link_group: egui::Id,
    set_bounds: Option<[f64; 2]>,
    segments: &[CornerSegment],
    shown: Option<&CornerSegment>,
    track_len: f64,
) {
    Plot::new("p_turns")
        .height(16.0)
        .link_axis(link_group, [true, false])
        .show_axes([false, true])
        .y_axis_min_width(Y_AXIS_WIDTH)
        .y_axis_formatter(|_, _| String::new())
        .show_grid(false)
        .show_background(false)
        .show_x(false)
        .show_y(false)
        .allow_boxed_zoom(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_double_click_reset(false)
        .show(ui, |plot_ui| {
            if let Some([x0, x1]) = set_bounds {
                plot_ui.set_plot_bounds(PlotBounds::from_min_max([x0, 0.0], [x1, 1.0]));
            }
            let m_per_px = plot_ui.transform().dvalue_dpos()[0];
            let mut free_from = f64::NEG_INFINITY;
            let mut in_order: Vec<&CornerSegment> = segments.iter().collect();
            in_order.sort_by(|a, b| a.apex_pct.total_cmp(&b.apex_pct));
            let is_shown = |s: &CornerSegment| shown.is_some_and(|shown| shown.id == s.id);
            let extent = |s: &CornerSegment| {
                let half = s.label.chars().count() as f64 * 3.6 * m_per_px;
                let x = s.apex_pct * track_len;
                (x, half, [x - half, x + half + 4.0 * m_per_px])
            };
            let reserved = shown.map(|s| extent(s).2);
            for s in in_order {
                let (x, half, [from, to]) = extent(s);
                let covers_shown = reserved.is_some_and(|r| from < r[1] && to > r[0]);
                if x - half < free_from || (covers_shown && !is_shown(s)) {
                    continue;
                }
                free_from = x + half + 4.0 * m_per_px;
                plot_ui.text(
                    egui_plot::Text::new(
                        PlotPoint::new(x, 0.5),
                        RichText::new(&s.label).size(11.0),
                    )
                    .color(if is_shown(s) { INK_COLOR } else { INK_MUTED }),
                );
            }
        });
}

/// The stretch (m) the plot shows in this frame.
fn visible_x(plot_ui: &egui_plot::PlotUi, set_bounds: Option<[f64; 2]>) -> [f64; 2] {
    let now = plot_ui.plot_bounds();
    set_bounds.unwrap_or([now.min()[0], now.max()[0]])
}

/// Keeps y fitted to `[y0, y1]`, preserving the linked x bounds when `set_bounds` is `None`.
fn fit_y_bounds(plot_ui: &mut egui_plot::PlotUi, set_bounds: Option<[f64; 2]>, [y0, y1]: [f64; 2]) {
    let h = y1 - y0;
    if !(y0.is_finite() && y1.is_finite() && h > 0.0) {
        return;
    }
    if let Some([x0, x1]) = set_bounds {
        plot_ui.set_plot_bounds(PlotBounds::from_min_max([x0, y0], [x1, y1]));
        return;
    }
    let now = plot_ui.plot_bounds();
    if now.height().is_finite()
        && now.height() > 0.0
        && (now.min()[1] - y0).abs().max((now.max()[1] - y1).abs()) > h * 0.001
    {
        // Only y: x belongs to the linked charts.
        let mid = now.center();
        let target_mid = 0.5 * (y0 + y1);
        plot_ui.translate_bounds(egui::vec2(0.0, (target_mid - mid.y) as f32));
        plot_ui.zoom_bounds(
            egui::vec2(1.0, (now.height() / h) as f32),
            PlotPoint::new(mid.x, target_mid),
        );
        plot_ui.ctx().request_repaint();
    }
}

/// Keeps y symmetric around zero: at least `floor`, more when `peak` of the visible x needs it.
fn fit_symmetric_y(
    plot_ui: &mut egui_plot::PlotUi,
    set_bounds: Option<[f64; 2]>,
    floor: f64,
    peak: impl Fn(f64, f64) -> f64,
) {
    let [x0, x1] = visible_x(plot_ui, set_bounds);
    let y = (peak(x0, x1) * 1.05).max(floor);
    fit_y_bounds(plot_ui, set_bounds, [-y, y]);
}

/// Zero and one round value each way, so a low chart still shows its scale.
fn symmetric_marks(input: egui_plot::GridInput) -> Vec<egui_plot::GridMark> {
    let top = input.bounds.1 * 0.95;
    if !(top.is_finite() && top > 0.0) {
        return Vec::new();
    }
    let decade = 10f64.powf(top.log10().floor());
    // Close enough together that the labels never end up too near zero to be drawn.
    let step = [8.0, 6.0, 5.0, 4.0, 3.0, 2.0, 1.5, 1.0]
        .into_iter()
        .map(|m| m * decade)
        .find(|s| *s <= top)
        .unwrap_or(decade);
    [-step, 0.0, step]
        .map(|value| egui_plot::GridMark {
            value,
            step_size: step,
        })
        .to_vec()
}

const DRAG_ZOOM_START: &str = "drag_zoom_start";
pub(super) const DRAG_ZOOM_REQ: &str = "drag_zoom_req";

/// Drops a drag in progress: the charts are about to show another stretch.
pub(super) fn cancel_drag_zoom(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove_temp::<[f64; 2]>(egui::Id::new(DRAG_ZOOM_START));
        d.remove_temp::<[f64; 2]>(egui::Id::new(DRAG_ZOOM_REQ));
    });
}

/// Garage 61-style zoom on every distance chart: drag across a stretch of track to zoom
/// all linked charts to it, double-click to go back to the full lap.
fn drag_select_zoom(plot_ui: &mut egui_plot::PlotUi) {
    let resp = plot_ui.response().clone();
    let ctx = plot_ui.ctx().clone();
    let start_id = egui::Id::new(DRAG_ZOOM_START);
    let req_id = egui::Id::new(DRAG_ZOOM_REQ);
    let pointer_x = plot_ui.pointer_coordinate().map(|p| p.x);

    if resp.double_clicked() {
        ctx.data_mut(|d| d.insert_temp(req_id, [0.0, f64::MAX]));
        return;
    }
    if resp.drag_started_by(egui::PointerButton::Primary) {
        if let Some(x) = pointer_x {
            ctx.data_mut(|d| d.insert_temp(start_id, [x, x]));
        }
    }
    let Some([x0, last]) = ctx.data(|d| d.get_temp::<[f64; 2]>(start_id)) else {
        return;
    };
    if !(resp.dragged() || resp.drag_stopped()) {
        return;
    }
    let x1 = pointer_x.unwrap_or(last);
    ctx.data_mut(|d| d.insert_temp(start_id, [x0, x1]));
    if resp.drag_stopped() {
        ctx.data_mut(|d| d.remove_temp::<[f64; 2]>(start_id));
        if (x1 - x0).abs() > 5.0 {
            ctx.data_mut(|d| d.insert_temp(req_id, [x0.min(x1), x0.max(x1)]));
        }
        return;
    }
    let b = plot_ui.plot_bounds();
    let (y0, y1) = (b.min()[1], b.max()[1]);
    plot_ui.polygon(
        egui_plot::Polygon::new(egui_plot::PlotPoints::from(vec![
            [x0, y0],
            [x1, y0],
            [x1, y1],
            [x0, y1],
        ]))
        .fill_color(Color32::from_rgba_unmultiplied(0xFF, 0xCF, 0x77, 28))
        .stroke(egui::Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(0xFF, 0xCF, 0x77, 120),
        )),
    );
}
