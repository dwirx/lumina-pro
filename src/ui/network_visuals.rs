use egui::{
    pos2, vec2, Align2, Color32, FontId, Frame, Margin, Painter, Pos2, Response, RichText, Sense,
    Shape, Stroke, Ui,
};

use crate::backend::network::{HistoryView, Traffic, LIVE_HISTORY_SECONDS};
use crate::types::format_bytes;

use super::theme;

pub(super) const DOWN: Color32 = theme::AUDIO_ACCENT_LIGHT;
pub(super) const UP: Color32 = theme::CLEANER_ACCENT_LIGHT;
pub(super) const LATENCY: Color32 = theme::ACCENT_LIGHT;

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
                        let rect = egui::Rect::from_center_size(point(x, y), vec2(5.3, 5.3) * unit);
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

pub(super) fn chart(ui: &mut Ui, history: &HistoryView, range: ChartRange) {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 134.0), Sense::hover());
    let painter = ui.painter_at(rect);
    let tick = FontId::proportional(10.5);
    painter.rect_filled(rect, 8.0, theme::SURFACE_ALT);
    let rates: Vec<_> = history
        .bins
        .iter()
        .map(|bin| {
            (bin.monitored_seconds > 0.0).then(|| Traffic {
                down: (bin.traffic.down as f64 / bin.monitored_seconds).round() as u64,
                up: (bin.traffic.up as f64 / bin.monitored_seconds).round() as u64,
            })
        })
        .collect();
    let Some(peak) = rates
        .iter()
        .flatten()
        .map(|rate| rate.down.max(rate.up))
        .max()
    else {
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
    };
    let scale = chart_scale(peak);
    let plot = egui::Rect::from_min_max(
        rect.left_top() + vec2(74.0, 13.0),
        rect.right_bottom() - vec2(14.0, 23.0),
    );
    if plot.width() <= 0.0 {
        return;
    }

    let width = plot.width() / rates.len() as f32;
    painter.rect_filled(plot, 2.0, theme::BG_DARK);
    // Paint contiguous recorded intervals as one rectangle so missing intervals stay distinct.
    let mut covered_from = None;
    for (index, reading) in rates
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
                egui::Rect::from_min_max(pos2(from, plot.top()), pos2(to, plot.bottom())),
                0.0,
                Color32::from_rgb(27, 36, 46),
            );
        }
    }

    for step in 0..=2 {
        let y = egui::lerp(plot.y_range(), step as f32 / 2.0);
        painter.hline(plot.x_range(), y, Stroke::new(1.0_f32, theme::BORDER));
        let value = (scale * f64::from(2 - step) / 2.0) as u64;
        painter.text(
            pos2(plot.left() - 9.0, y),
            Align2::RIGHT_CENTER,
            rate(Some(value)),
            tick.clone(),
            theme::TEXT_SECONDARY,
        );
    }
    let units = range.units();
    for step in 0..=4 {
        let x = egui::lerp(plot.x_range(), step as f32 / 4.0);
        painter.vline(x, plot.y_range(), Stroke::new(1.0_f32, theme::BORDER_SUBTLE));
        let label = if step == 4 {
            "Now".to_owned()
        } else {
            format!("−{}", range.age(units * (4 - step) / 4))
        };
        painter.text(
            pos2(x, plot.bottom() + 6.0),
            match step {
                0 => Align2::LEFT_TOP,
                4 => Align2::RIGHT_TOP,
                _ => Align2::CENTER_TOP,
            },
            label,
            tick.clone(),
            theme::TEXT_SECONDARY,
        );
    }

    let position = |i: usize, rate: u64| {
        pos2(
            plot.left() + (i as f32 + 0.5) * width,
            plot.bottom() - plot.height() * (rate as f64 / scale) as f32,
        )
    };
    let data_painter = painter.with_clip_rect(plot.expand(1.0));
    match range {
        ChartRange::Live => paint_live(&data_painter, &rates, position, plot.bottom()),
        ChartRange::History(_) => {
            let bar_width = (width * 0.33).clamp(1.0, 9.0);
            for (index, value) in rates.iter().enumerate() {
                let Some(value) = value else { continue };
                let center = position(index, 0).x;
                for (rate, color, x) in [
                    (value.down, DOWN, center - 0.5 - bar_width),
                    (value.up, UP, center + 0.5),
                ] {
                    let floor = if rate == 0 { 1.0 } else { 2.0 };
                    let top = position(index, rate).y.min(plot.bottom() - floor);
                    data_painter.rect_filled(
                        egui::Rect::from_min_max(pos2(x, top), pos2(x + bar_width, plot.bottom())),
                        0.0,
                        color.gamma_multiply(if rate == 0 { 0.50 } else { 0.90 }),
                    );
                }
            }
        }
    }

    if let Some(pos) = response.hover_pos().filter(|pos| plot.contains(*pos)) {
        let index = (((pos.x - plot.left()) / width) as usize).min(rates.len() - 1);
        let x = position(index, 0).x;
        painter.vline(x, plot.y_range(), Stroke::new(1.0_f32, theme::TEXT_MUTED));
        let from = units - index as u64 * units / rates.len() as u64;
        let to = units - (index + 1) as u64 * units / rates.len() as u64;
        let label = if to == 0 {
            format!("Last {}", range.age(from))
        } else {
            format!("{} to {} ago", range.age(from), range.age(to))
        };
        if let Some(value) = rates[index] {
            if matches!(range, ChartRange::Live) {
                for (number, color) in [(value.down, DOWN), (value.up, UP)] {
                    painter.circle_filled(position(index, number), 3.4, color);
                }
            }
            let bin = history.bins[index];
            response.on_hover_text(format!(
                "{label}\nDownload  {} avg · {}\nUpload  {} avg · {}",
                rate(Some(value.down)),
                format_bytes(bin.traffic.down),
                rate(Some(value.up)),
                format_bytes(bin.traffic.up),
            ));
        } else {
            response.on_hover_text(format!("{label}\nNo recording"));
        }
    }
}

fn paint_live(
    painter: &Painter,
    rates: &[Option<Traffic>],
    position: impl Fn(usize, u64) -> Pos2,
    bottom: f32,
) {
    for (color, component) in [
        (DOWN, (|value: Traffic| value.down) as fn(Traffic) -> u64),
        (UP, |value: Traffic| value.up),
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
                add_chart_quad(&mut mesh, last, current, bottom, color);
            }
            previous = Some(current);
        }
        painter.add(Shape::mesh(mesh));
        let mut series = Vec::new();
        for (index, reading) in rates.iter().enumerate() {
            if let Some(reading) = reading {
                series.push(position(index, component(*reading)));
            } else {
                paint_series(painter, std::mem::take(&mut series), color);
            }
        }
        paint_series(painter, series, color);
    }
}

fn paint_series(painter: &Painter, points: Vec<Pos2>, color: Color32) {
    match points.as_slice() {
        [] => {}
        [point] => {
            painter.circle_filled(*point, 2.5, color);
        }
        _ => {
            painter.add(Shape::line(points, Stroke::new(1.8_f32, color)));
        }
    }
}

fn add_chart_quad(mesh: &mut egui::Mesh, left: Pos2, right: Pos2, bottom: f32, color: Color32) {
    let base = mesh.vertices.len() as u32;
    let tint = color.gamma_multiply(0.19);
    mesh.colored_vertex(left, tint);
    mesh.colored_vertex(right, tint);
    mesh.colored_vertex(pos2(right.x, bottom), Color32::TRANSPARENT);
    mesh.colored_vertex(pos2(left.x, bottom), Color32::TRANSPARENT);
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
}

fn chart_scale(peak: u64) -> f64 {
    peak.max(1024)
        .checked_next_power_of_two()
        .unwrap_or(u64::MAX) as f64
}
