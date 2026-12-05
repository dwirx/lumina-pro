use egui::{
    pos2, vec2, Align2, Color32, FontId, Frame, Margin, Painter, Pos2, Rect, Response, RichText,
    Rounding, Sense, Shape, Stroke, Ui,
};

use crate::backend::network::{HistoryView, Traffic, LIVE_HISTORY_SECONDS};
use crate::types::format_bytes;

use super::theme;

pub(super) const DOWN: Color32 = theme::AUDIO_ACCENT_LIGHT;
pub(super) const UP: Color32 = theme::CLEANER_ACCENT_LIGHT;
pub(super) const LATENCY: Color32 = theme::ACCENT_LIGHT;

const CHART_HEIGHT: f32 = 152.0;
const Y_GRID_STEPS: u32 = 4;
const NICE_STEPS: &[f64] = &[
    1.0, 2.0, 4.0, 5.0, 8.0, 10.0, 16.0, 20.0, 25.0, 32.0, 40.0, 50.0, 64.0, 80.0, 100.0, 128.0,
    160.0, 200.0, 256.0, 320.0, 400.0, 512.0, 640.0, 800.0, 1024.0,
];

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Network,
    Download,
    Upload,
    History,
    Gauge,
    Globe,
    Apps,
    Latency,
    Jitter,
    Search,
    Proxy,
}

impl Icon {
    pub(super) fn draw(self, painter: &Painter, center: Pos2, size: f32, color: Color32) {
        let unit = size / 20.0;
        let point = |x: f32, y: f32| center + vec2(x, y) * unit;
        let stroke = Stroke::new((1.55 * unit).max(1.1), color);
        let line = |points: &[(f32, f32)]| {
            painter.add(Shape::line(
                points.iter().map(|&(x, y)| point(x, y)).collect(),
                stroke,
            ));
        };
        let circle = |x, y, radius| {
            painter.circle_stroke(point(x, y), radius * unit, stroke);
        };
        match self {
            Self::Network => {
                for radius in [7.6, 5.0, 2.7] {
                    arc(
                        painter,
                        point(0.0, 5.0),
                        radius * unit,
                        -2.39,
                        -0.75,
                        stroke,
                    );
                }
                painter.circle_filled(point(0.0, 5.8), unit, color);
            }
            Self::Download | Self::Upload => {
                let direction = if matches!(self, Self::Download) {
                    1.0
                } else {
                    -1.0
                };
                line(&[(0.0, -6.0 * direction), (0.0, 4.3 * direction)]);
                line(&[
                    (-4.0, 0.4 * direction),
                    (0.0, 4.3 * direction),
                    (4.0, 0.4 * direction),
                ]);
                line(&[(-6.0, 5.0), (-6.0, 7.1), (6.0, 7.1), (6.0, 5.0)]);
            }
            Self::History => {
                line(&[(-7.0, -6.0), (-7.0, 6.0), (7.0, 6.0)]);
                line(&[(-5.0, 2.8), (-1.5, -0.8), (1.0, 1.0), (6.0, -4.6)]);
            }
            Self::Gauge => {
                arc(painter, center, 7.2 * unit, -3.46, 0.32, stroke);
                line(&[(0.0, 1.5), (4.0, -3.1)]);
                painter.circle_filled(point(0.0, 1.5), 1.2 * unit, color);
                line(&[(-4.0, 6.0), (4.0, 6.0)]);
            }
            Self::Globe => {
                circle(0.0, 0.0, 7.0);
                let meridian: Vec<_> = (0..=24)
                    .map(|index| {
                        let a = index as f32 * std::f32::consts::TAU / 24.0;
                        point(3.4 * a.cos(), 7.0 * a.sin())
                    })
                    .collect();
                painter.add(Shape::line(meridian, stroke));
                line(&[(-6.7, 0.0), (6.7, 0.0)]);
            }
            Self::Apps => {
                for x in [-4.0, 4.0] {
                    for y in [-4.0, 4.0] {
                        let rect = Rect::from_center_size(point(x, y), vec2(5.3, 5.3) * unit);
                        painter.rect_stroke(rect, 1.0 * unit, stroke);
                    }
                }
            }
            Self::Latency => {
                circle(0.0, 0.8, 6.3);
                line(&[(0.0, -6.0), (0.0, -8.0)]);
                line(&[(0.0, -3.0), (0.0, 1.0), (3.0, 2.7)]);
            }
            Self::Jitter => {
                line(&[
                    (-8.0, 1.0),
                    (-5.0, 1.0),
                    (-2.5, -4.0),
                    (0.0, 4.5),
                    (3.0, -2.0),
                    (5.4, 1.0),
                    (8.0, 1.0),
                ]);
            }
            Self::Search => {
                circle(-1.5, -1.5, 4.5);
                line(&[(2.0, 2.0), (6.0, 6.0)]);
            }
            Self::Proxy => theme::draw_shield_icon(painter, center, size * 0.9, color),
        }
    }

    pub(super) fn badge(self, ui: &mut Ui, size: f32, color: Color32, fill: Color32) {
        let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
        ui.painter().rect_filled(rect, size * 0.26, fill);
        self.draw(ui.painter(), rect.center(), size * 0.66, color);
    }
}

fn arc(painter: &Painter, center: Pos2, radius: f32, start: f32, end: f32, stroke: Stroke) {
    painter.add(Shape::line(
        (0..=16)
            .map(|index| {
                let angle = start + (end - start) * index as f32 / 16.0;
                center + radius * vec2(angle.cos(), angle.sin())
            })
            .collect(),
        stroke,
    ));
}

pub(super) fn card(ui: &mut Ui, show: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(theme::CARD_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .rounding(theme::CARD_ROUNDING)
        .inner_margin(Margin::symmetric(14.0, 12.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            show(ui);
        });
}

pub(super) fn section(ui: &mut Ui, icon: Icon, label: &str, accent: Color32) {
    icon.badge(ui, 30.0, accent, accent.gamma_multiply(0.10));
    ui.label(RichText::new(label).size(15.0).strong());
}

pub(super) fn action(ui: &mut Ui, label: &str, primary: bool, enabled: bool) -> Response {
    let text = RichText::new(label).size(12.0).strong().color(if primary {
        DOWN
    } else {
        theme::TEXT_PRIMARY
    });
    let mut button = egui::Button::new(text).min_size(vec2(0.0, 28.0));
    if primary {
        button = button
            .fill(theme::AUDIO_SOFT_BG)
            .stroke(Stroke::new(1.0_f32, theme::AUDIO_BORDER));
    }
    ui.add_enabled(enabled, button)
}

pub(super) fn status_dot(ui: &mut Ui, label: &str, color: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let (rect, _) = ui.allocate_exact_size(vec2(9.0, 11.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 3.25, color);
        ui.label(RichText::new(label).size(11.5).color(color).strong());
    });
}

pub(super) fn rate(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "—".into(), |bytes| format!("{}/s", format_bytes(bytes)))
}

pub(super) fn duration(minutes: u64) -> String {
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        if minutes.is_multiple_of(60) {
            format!("{}h", minutes / 60)
        } else {
            format!("{}h {}m", minutes / 60, minutes % 60)
        }
    } else if minutes.is_multiple_of(24 * 60) {
        format!("{}d", minutes / (24 * 60))
    } else {
        format!("{}d {}h", minutes / (24 * 60), minutes % (24 * 60) / 60)
    }
}

#[derive(Clone, Copy)]
pub(super) enum ChartRange {
    Live,
    History(u64),
}

impl ChartRange {
    fn units(self) -> u64 {
        match self {
            Self::Live => LIVE_HISTORY_SECONDS,
            Self::History(minutes) => minutes,
        }
    }

    fn age(self, units: u64) -> String {
        match self {
            Self::Live => format!("{units}s"),
            Self::History(_) => duration(units),
        }
    }
}

/// Precomputed per-bin rates and axis scale cached alongside `HistoryView` so
/// pointer-hover and repaint frames do zero re-bucketing or heap allocations.
pub(super) struct ChartModel {
    pub(super) rates: Vec<Option<Traffic>>,
    pub(super) peak: Option<u64>,
    pub(super) peak_down: u64,
    pub(super) peak_up: u64,
    pub(super) scale: f64,
    pub(super) has_gaps: bool,
}

impl ChartModel {
    pub(super) fn from_history(history: &HistoryView) -> Self {
        let mut rates = Vec::with_capacity(history.bins.len());
        let mut peak: Option<u64> = None;
        let mut peak_down: u64 = 0;
        let mut peak_up: u64 = 0;
        let mut has_gaps = false;

        for bin in &history.bins {
            if bin.monitored_seconds.is_finite() && bin.monitored_seconds > 0.0 {
                let down = safe_rate_u64(bin.traffic.down, bin.monitored_seconds);
                let up = safe_rate_u64(bin.traffic.up, bin.monitored_seconds);
                peak_down = peak_down.max(down);
                peak_up = peak_up.max(up);
                let bin_peak = down.max(up);
                peak = Some(peak.map_or(bin_peak, |current| current.max(bin_peak)));
                rates.push(Some(Traffic { down, up }));
            } else {
                has_gaps = true;
                rates.push(None);
            }
        }

        let scale = nice_rate_scale(peak.unwrap_or(0));
        Self {
            rates,
            peak,
            peak_down,
            peak_up,
            scale,
            has_gaps,
        }
    }
}

fn safe_rate_u64(bytes: u64, seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    let value = (bytes as f64 / seconds).round();
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= u64::MAX as f64 {
        u64::MAX
    } else {
        value as u64
    }
}

/// Computes a smooth, binary-friendly Y-axis ceiling with headroom so peaks
/// never clip against the top border and Y-axis ticks stay clean & stable.
pub(super) fn nice_rate_scale(peak: u64) -> f64 {
    let target = (peak as f64 * 1.12).max(1024.0);
    if !target.is_finite() {
        return u64::MAX as f64;
    }

    let mut unit = 1024.0_f64;
    while target > unit * 1024.0 && unit < 1.152_921_504_606_847e18 {
        unit *= 1024.0;
    }
    let normalized = target / unit;
    for &step in NICE_STEPS {
        if normalized <= step {
            let candidate = step * unit;
            if candidate.is_finite() {
                return candidate;
            }
        }
    }
    let fallback = (normalized.ceil() * unit).min(u64::MAX as f64);
    if fallback.is_finite() && fallback >= 1024.0 {
        fallback
    } else {
        u64::MAX as f64
    }
}

#[cfg(test)]
pub(super) fn chart(ui: &mut Ui, history: &HistoryView, range: ChartRange) {
    let model = ChartModel::from_history(history);
    chart_with_model(ui, history, &model, range);
}

pub(super) fn chart_with_model(
    ui: &mut Ui,
    history: &HistoryView,
    model: &ChartModel,
    range: ChartRange,
) {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), CHART_HEIGHT), Sense::hover());
    let painter = ui.painter_at(rect);
    let tick = FontId::proportional(10.0);

    painter.rect_filled(rect, 8.0, theme::SURFACE_ALT);
    painter.rect_stroke(rect, 8.0, Stroke::new(1.0_f32, theme::BORDER_SUBTLE));

    if model.peak.is_none() || model.rates.is_empty() {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            if matches!(range, ChartRange::Live) {
                "Waiting for live traffic samples"
            } else {
                "No traffic recorded in this range"
            },
            FontId::proportional(13.0),
            theme::TEXT_SECONDARY,
        );
        return;
    }

    let scale = model.scale.max(1024.0);
    let plot = Rect::from_min_max(
        rect.left_top() + vec2(78.0, 14.0),
        rect.right_bottom() - vec2(14.0, 24.0),
    );
    if plot.width() <= 4.0 || plot.height() <= 4.0 {
        return;
    }

    let bin_count = model.rates.len();
    let width = plot.width() / bin_count as f32;
    painter.rect_filled(plot, 3.0, theme::BG_DARK);

    // Paint contiguous recorded intervals as one band so unrecorded gaps stay distinct.
    let mut covered_from = None;
    for (index, reading) in model
        .rates
        .iter()
        .map(Option::is_some)
        .chain(std::iter::once(false))
        .enumerate()
    {
        if reading {
            covered_from.get_or_insert(index);
        } else if let Some(first) = covered_from.take() {
            let from = plot.left() + first as f32 * width;
            let to = plot.left() + index as f32 * width;
            painter.rect_filled(
                Rect::from_min_max(pos2(from, plot.top()), pos2(to, plot.bottom())),
                0.0,
                Color32::from_rgb(24, 34, 46),
            );
        }
    }

    // Horizontal gridlines & Y-axis rate labels (4 clean intervals: 100%, 75%, 50%, 25%, 0%).
    for step in 0..=Y_GRID_STEPS {
        let frac = step as f32 / Y_GRID_STEPS as f32;
        let y = egui::lerp(plot.y_range(), frac);
        if step == Y_GRID_STEPS || step == 0 {
            painter.hline(
                plot.x_range(),
                y,
                Stroke::new(1.0_f32, theme::BORDER.gamma_multiply(0.85)),
            );
        } else {
            draw_dashed_hline(
                &painter,
                plot.left(),
                plot.right(),
                y,
                4.0,
                4.0,
                Stroke::new(1.0_f32, theme::BORDER.gamma_multiply(0.55)),
            );
        }
        let value = ((scale * f64::from(Y_GRID_STEPS - step) / f64::from(Y_GRID_STEPS)).round())
            .clamp(0.0, u64::MAX as f64) as u64;
        painter.text(
            pos2(plot.left() - 8.0, y),
            Align2::RIGHT_CENTER,
            rate(Some(value)),
            tick.clone(),
            if step == 0 {
                theme::TEXT_SECONDARY
            } else {
                theme::TEXT_MUTED
            },
        );
    }

    // Adaptive X-axis gridlines & time labels so narrow viewports never crowd labels.
    let units = range.units();
    let x_steps: u64 = if plot.width() >= 320.0 { 4 } else { 2 };
    for step in 0..=x_steps {
        let x = egui::lerp(plot.x_range(), step as f32 / x_steps as f32);
        if step > 0 && step < x_steps {
            painter.vline(
                x,
                plot.y_range(),
                Stroke::new(1.0_f32, theme::BORDER_SUBTLE.gamma_multiply(0.75)),
            );
        }
        let label = if step == x_steps {
            "Now".to_owned()
        } else {
            format!("−{}", range.age(units * (x_steps - step) / x_steps))
        };
        painter.text(
            pos2(x, plot.bottom() + 6.0),
            if step == 0 {
                Align2::LEFT_TOP
            } else if step == x_steps {
                Align2::RIGHT_TOP
            } else {
                Align2::CENTER_TOP
            },
            label,
            tick.clone(),
            theme::TEXT_SECONDARY,
        );
    }

    let hover_pos = response.hover_pos().filter(|pos| plot.contains(*pos));
    let hovered_index = hover_pos.map(|pos| {
        (((pos.x - plot.left()) / width).floor().max(0.0) as usize).min(bin_count - 1)
    });

    let position = |i: usize, value: u64| {
        let ratio = if scale.is_finite() && scale > 0.0 {
            (value as f64 / scale).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        pos2(
            plot.left() + (i as f32 + 0.5) * width,
            plot.bottom() - plot.height() * ratio,
        )
    };

    // Subtle highlight column behind hovered bin.
    if let Some(index) = hovered_index {
        let band_left = plot.left() + index as f32 * width;
        let band_right = (band_left + width).min(plot.right());
        painter.rect_filled(
            Rect::from_min_max(pos2(band_left, plot.top()), pos2(band_right, plot.bottom())),
            0.0,
            Color32::from_rgba_unmultiplied(180, 210, 255, 14),
        );
    }

    let data_painter = painter.with_clip_rect(plot.expand(1.5));
    match range {
        ChartRange::Live => paint_live(&data_painter, &model.rates, position, plot.bottom()),
        ChartRange::History(_) => {
            let bar_width = (width * 0.34).clamp(1.2, 10.0);
            let top_round = Rounding {
                nw: 1.5,
                ne: 1.5,
                sw: 0.0,
                se: 0.0,
            };
            for (index, value) in model.rates.iter().enumerate() {
                let Some(value) = value else { continue };
                let is_hovered = hovered_index == Some(index);
                let center = position(index, 0).x;
                for (rate_val, color, x) in [
                    (value.down, DOWN, center - 0.5 - bar_width),
                    (value.up, UP, center + 0.5),
                ] {
                    let floor = if rate_val == 0 { 1.0 } else { 2.0 };
                    let top = position(index, rate_val).y.min(plot.bottom() - floor);
                    let alpha = if is_hovered {
                        1.0
                    } else if rate_val == 0 {
                        0.42
                    } else {
                        0.88
                    };
                    data_painter.rect_filled(
                        Rect::from_min_max(pos2(x, top), pos2(x + bar_width, plot.bottom())),
                        top_round,
                        color.gamma_multiply(alpha),
                    );
                }
            }
        }
    }

    // Crisp outer plot border drawn over fills so edges stay sharp.
    painter.rect_stroke(plot, 3.0, Stroke::new(1.0_f32, theme::BORDER));

    // Interactive crosshair + ring markers + styled hover tooltip.
    if let (Some(pos), Some(index)) = (hover_pos, hovered_index) {
        let x = position(index, 0).x;
        draw_dashed_vline(
            &painter,
            x,
            plot.top(),
            plot.bottom(),
            3.0,
            3.0,
            Stroke::new(1.0_f32, theme::TEXT_SECONDARY.gamma_multiply(0.8)),
        );
        draw_dashed_hline(
            &painter,
            plot.left(),
            plot.right(),
            pos.y.clamp(plot.top(), plot.bottom()),
            3.0,
            4.0,
            Stroke::new(1.0_f32, theme::TEXT_MUTED.gamma_multiply(0.45)),
        );

        if let Some(value) = model.rates.get(index).copied().flatten() {
            for (number, color) in [(value.up, UP), (value.down, DOWN)] {
                let pt = position(index, number);
                painter.circle_filled(pt, 4.4, theme::BG_DARK);
                painter.circle_stroke(pt, 3.6, Stroke::new(2.0_f32, color));
                painter.circle_filled(pt, 1.8, color);
            }
        }

        let count = bin_count as u64;
        let from = units.saturating_sub((index as u64).saturating_mul(units) / count);
        let to = units.saturating_sub(((index as u64) + 1).saturating_mul(units) / count);
        let time_label = if to == 0 {
            format!("Last {}", range.age(from.max(1)))
        } else {
            format!("{} to {} ago", range.age(from), range.age(to))
        };

        let hovered_rate = model.rates.get(index).copied().flatten();
        let hovered_bin = history.bins.get(index).copied();
        response.on_hover_ui(|ui| {
            ui.set_min_width(185.0);
            ui.label(
                RichText::new(&time_label)
                    .size(11.5)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
            ui.add_space(3.0);
            if let (Some(value), Some(bin)) = (hovered_rate, hovered_bin) {
                tooltip_metric_row(
                    ui,
                    "Download",
                    DOWN,
                    &rate(Some(value.down)),
                    &format_bytes(bin.traffic.down),
                );
                tooltip_metric_row(
                    ui,
                    "Upload",
                    UP,
                    &rate(Some(value.up)),
                    &format_bytes(bin.traffic.up),
                );
                ui.add_space(2.0);
                ui.separator();
                ui.add_space(1.0);
                let combined_rate = value.down.saturating_add(value.up);
                let combined_bytes = bin.traffic.down.saturating_add(bin.traffic.up);
                tooltip_metric_row(
                    ui,
                    "Total",
                    theme::TEXT_SECONDARY,
                    &rate(Some(combined_rate)),
                    &format_bytes(combined_bytes),
                );
            } else {
                ui.label(
                    RichText::new("No recording in this interval")
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
            }
        });
    }
}

fn tooltip_metric_row(ui: &mut Ui, label: &str, color: Color32, avg_rate: &str, volume: &str) {
    ui.horizontal(|ui| {
        let (dot_rect, _) = ui.allocate_exact_size(vec2(8.0, 12.0), Sense::hover());
        ui.painter().circle_filled(dot_rect.center(), 3.0, color);
        ui.label(
            RichText::new(label)
                .size(11.0)
                .color(theme::TEXT_SECONDARY),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format!("· {volume}"))
                    .size(10.5)
                    .color(theme::TEXT_MUTED),
            );
            ui.label(
                RichText::new(avg_rate)
                    .size(11.0)
                    .monospace()
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            );
        });
    });
}

fn paint_live(
    painter: &Painter,
    rates: &[Option<Traffic>],
    position: impl Fn(usize, u64) -> Pos2,
    bottom: f32,
) {
    // Draw Upload first and Download second so Download sits crisply on top.
    for (color, stroke_w, alpha, component) in [
        (UP, 1.65_f32, 0.16_f32, (|value: Traffic| value.up) as fn(Traffic) -> u64),
        (DOWN, 2.05_f32, 0.22_f32, |value: Traffic| value.down),
    ] {
        let mut mesh = egui::Mesh::default();
        let mut previous = None;
        for (index, reading) in rates.iter().enumerate() {
            let Some(reading) = reading else {
                previous = None;
                continue;
            };
            let current = position(index, component(*reading));
            if let Some(last) = previous {
                add_chart_quad(&mut mesh, last, current, bottom, color, alpha);
            }
            previous = Some(current);
        }
        if !mesh.vertices.is_empty() {
            painter.add(Shape::mesh(mesh));
        }

        let mut series = Vec::new();
        let mut latest_point = None;
        for (index, reading) in rates.iter().enumerate() {
            if let Some(reading) = reading {
                let pt = position(index, component(*reading));
                series.push(pt);
                latest_point = Some(pt);
            } else {
                paint_series(painter, std::mem::take(&mut series), color, stroke_w);
            }
        }
        paint_series(painter, series, color, stroke_w);

        // Subtle live indicator dot on the most recent sample.
        if let Some(pt) = latest_point {
            painter.circle_filled(pt, 3.6, color.gamma_multiply(0.28));
            painter.circle_filled(pt, 2.1, color);
        }
    }
}

fn paint_series(painter: &Painter, points: Vec<Pos2>, color: Color32, stroke_width: f32) {
    match points.as_slice() {
        [] => {}
        [point] => {
            painter.circle_filled(*point, 2.6, color);
        }
        _ => {
            painter.add(Shape::line(points, Stroke::new(stroke_width, color)));
        }
    }
}

fn add_chart_quad(
    mesh: &mut egui::Mesh,
    left: Pos2,
    right: Pos2,
    bottom: f32,
    color: Color32,
    alpha: f32,
) {
    let base = mesh.vertices.len() as u32;
    let tint = color.gamma_multiply(alpha);
    mesh.colored_vertex(left, tint);
    mesh.colored_vertex(right, tint);
    mesh.colored_vertex(pos2(right.x, bottom), Color32::TRANSPARENT);
    mesh.colored_vertex(pos2(left.x, bottom), Color32::TRANSPARENT);
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
}

fn draw_dashed_hline(
    painter: &Painter,
    x0: f32,
    x1: f32,
    y: f32,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let mut x = x0;
    let step = (dash + gap).max(1.0);
    while x < x1 {
        let end = (x + dash).min(x1);
        painter.line_segment([pos2(x, y), pos2(end, y)], stroke);
        x += step;
    }
}

fn draw_dashed_vline(
    painter: &Painter,
    x: f32,
    y0: f32,
    y1: f32,
    dash: f32,
    gap: f32,
    stroke: Stroke,
) {
    let mut y = y0;
    let step = (dash + gap).max(1.0);
    while y < y1 {
        let end = (y + dash).min(y1);
        painter.line_segment([pos2(x, y), pos2(x, end)], stroke);
        y += step;
    }
}

/// Compact mini-sparkline for the live Download / Upload rate cards.
pub(super) fn sparkline(
    ui: &mut Ui,
    samples: &[Option<u64>],
    scale: f64,
    color: Color32,
    size: egui::Vec2,
) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    let inner = rect.shrink2(vec2(1.0, 2.0));
    if samples.len() < 2 || inner.width() <= 2.0 || inner.height() <= 2.0 {
        return;
    }
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1024.0
    };
    let step_x = inner.width() / (samples.len() - 1) as f32;
    let point = |i: usize, v: u64| {
        let ratio = (v as f64 / scale).clamp(0.0, 1.0) as f32;
        pos2(
            inner.left() + i as f32 * step_x,
            inner.bottom() - inner.height() * ratio,
        )
    };

    let mut mesh = egui::Mesh::default();
    let mut prev = None;
    let mut series = Vec::with_capacity(samples.len());
    let mut last_pt = None;
    for (i, sample) in samples.iter().enumerate() {
        if let Some(v) = sample {
            let pt = point(i, *v);
            if let Some(p) = prev {
                add_chart_quad(&mut mesh, p, pt, inner.bottom(), color, 0.22);
            }
            prev = Some(pt);
            last_pt = Some(pt);
            series.push(pt);
        } else {
            prev = None;
            paint_series(&painter, std::mem::take(&mut series), color, 1.45);
        }
    }
    if !mesh.vertices.is_empty() {
        painter.add(Shape::mesh(mesh));
    }
    paint_series(&painter, series, color, 1.45);
    if let Some(pt) = last_pt {
        painter.circle_filled(pt, 2.0, color);
    }
}

/// Sleek horizontal bar used inside Speed Test metric cards.
pub(super) fn speed_bar(ui: &mut Ui, fraction: f32, color: Color32) {
    let width = ui.available_width().max(0.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 3.5), Sense::hover());
    let painter = ui.painter();
    let rounding = Rounding::same(2.0);
    painter.rect_filled(rect, rounding, theme::CONTROL_BG);
    let clamped = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if clamped > 0.005 {
        let fill_w = (rect.width() * clamped).max(3.5).min(rect.width());
        let fill_rect = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
        painter.rect_filled(fill_rect, rounding, color);
    }
}
