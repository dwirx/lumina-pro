use std::time::{Duration, Instant};
use std::{net::Ipv4Addr, path::PathBuf};

use egui::{pos2, vec2, Align, Color32, Frame, Layout, Margin, Rect, RichText, Sense, Stroke, Ui};

use crate::backend::charging::{
    self, Monitor, Settings, Snapshot, SnapshotSink, Totals, WallSource,
};

use super::theme;
#[path = "charging_data_panel.rs"]
mod data_panel;

const ACCENT: Color32 = theme::CLEANER_ACCENT_LIGHT;

#[derive(PartialEq, Eq, Default)]
enum View {
    #[default]
    History,
    Calculator,
    Settings,
    Data,
}

#[derive(Default)]
pub struct ChargingPanel {
    monitor: Option<Monitor>,
    cached_revision: Option<u64>,
    cached_snapshot: Snapshot,
    view: View,
    draft: Option<Settings>,
    save_failed: bool,
    calculator: Calculator,
    last_power_state: Option<(Option<bool>, bool)>,
    power_transition: Option<Instant>,
    meter_address_input: Option<String>,
    data: data_panel::DataPanel,
}

impl ChargingPanel {
    pub fn attach(&mut self, database: Option<PathBuf>, sink: Option<SnapshotSink>) {
        self.monitor = Some(Monitor::new(database, sink));
        self.cached_revision = None;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.monitor
            .as_ref()
            .map_or_else(Snapshot::default, Monitor::snapshot)
    }

    fn refresh_cached_snapshot(&mut self) -> &Snapshot {
        if let Some(monitor) = &self.monitor {
            let rev = monitor.revision();
            if self.cached_revision != Some(rev) {
                self.cached_snapshot = monitor.snapshot();
                self.cached_revision = Some(rev);
            }
        }
        &self.cached_snapshot
    }

    pub fn save_position(&self, panel: charging::PanelWindow, position: [f32; 2]) -> bool {
        self.monitor
            .as_ref()
            .is_some_and(|monitor| monitor.save_position(panel, position))
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let snapshot = self.refresh_cached_snapshot().clone();
        if ui.input(|input| input.viewport().minimized != Some(true)) {
            ui.ctx()
                .request_repaint_after(charging::CONNECTION_INTERVAL / 2);
        }
        let state = (snapshot.battery.plugged_in, snapshot.battery.charging);
        if snapshot.ready && self.last_power_state != Some(state) {
            self.last_power_state = Some(state);
            self.power_transition = Some(Instant::now());
        }
        let pulse = self
            .power_transition
            .map(|start| start.elapsed().as_secs_f32() / 1.2)
            .filter(|phase| *phase < 1.0 && ui.style().animation_time > 0.0);
        if pulse.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        }
        egui::ScrollArea::vertical()
            .id_salt("charging-cost")
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 9.0;
                live_card(ui, &snapshot, pulse);
                ui.columns(2, |columns| {
                    cost_card(&mut columns[0], "Today", snapshot.today);
                    cost_card(&mut columns[1], "This month", snapshot.month);
                });
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.view, View::History, "Daily history");
                    ui.selectable_value(&mut self.view, View::Calculator, "Calculator");
                    ui.selectable_value(&mut self.view, View::Settings, "Settings");
                    ui.selectable_value(&mut self.view, View::Data, "Data");
                });
                if let Some(error) = &snapshot.error {
                    ui.label(RichText::new(error).color(theme::STATUS_ERR));
                }
                match self.view {
                    View::History => history(ui, &snapshot),
                    View::Calculator => self.calculator.show(ui, snapshot.settings),
                    View::Settings => self.settings(ui, &snapshot),
                    View::Data => {
                        if self
                            .data
                            .show(ui, self.monitor.as_ref(), snapshot.storage_available)
                        {
                            self.draft = None;
                            self.meter_address_input = None;
                        }
                    }
                }
            });
    }

    fn settings(&mut self, ui: &mut Ui, snapshot: &Snapshot) {
        if self.draft == Some(snapshot.settings) {
            self.draft = None;
            self.meter_address_input = None;
        }
        let initial = self.draft.unwrap_or(snapshot.settings);
        let mut settings = initial;
        let saved_meter = snapshot
            .settings
            .meter_address
            .map_or_else(String::new, |ip| ip.to_string());
        let mut meter_address = self
            .meter_address_input
            .clone()
            .unwrap_or_else(|| saved_meter.clone());
        let mut apply = false;
        let mut discard = false;
        card(ui, |ui| {
            ui.label(RichText::new("Electricity rate and tracking").strong());
            ui.add_enabled_ui(snapshot.storage_available && snapshot.ready, |ui| {
                egui::Grid::new("charging-settings-grid")
                    .num_columns(2)
                    .spacing([20.0, 7.0])
                    .show(ui, |ui| {
                        ui.label("Record AC power history");
                        ui.checkbox(&mut settings.enabled, "While Lumina is running");
                        ui.end_row();
                        ui.label("Electricity location");
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut settings.away, false, "Home");
                            ui.selectable_value(&mut settings.away, true, "Away");
                        });
                        ui.end_row();
                        ui.label("PLN household preset");
                        egui::ComboBox::from_id_salt("pln-household-rate")
                            .selected_text(charging::PLN_PRESETS.iter()
                                .find(|(_, price)| (*price - settings.home_rate).abs() < 0.005)
                                .map_or("Custom home tariff", |(label, _)| *label))
                            .show_ui(ui, |ui| {
                                for (label, price) in charging::PLN_PRESETS {
                                    if ui.selectable_label((price - settings.home_rate).abs() < 0.005,
                                        format!("{label} · {}/kWh", rupiah(price))).clicked() {
                                        settings.home_rate = price;
                                    }
                                }
                            });
                        ui.end_row();
                        input(ui, "Home tariff", &mut settings.home_rate, 0.0..=100_000.0, " Rp/kWh", 2);
                        input(ui, "Away tariff", &mut settings.away_rate, 0.0..=100_000.0, " Rp/kWh", 2);
                        ui.label("Power source");
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut settings.use_meter, false, "System + battery estimate");
                            ui.selectable_value(&mut settings.use_meter, true, "Manual wall readings");
                        });
                        ui.end_row();
                        ui.label("Shelly live meter IPv4");
                        ui.add(egui::TextEdit::singleline(&mut meter_address).desired_width(150.0).hint_text("192.168.1.50"));
                        ui.end_row();
                        if settings.use_meter {
                            input(ui, "Wall power while charging", &mut settings.meter_watts, 0.1..=1_000.0, " W", 1);
                        }
                        input(ui, "Measured wall power at battery idle", &mut settings.idle_meter_watts, 0.0..=1_000.0, " W", 1);
                        if !settings.use_meter || settings.idle_meter_watts == 0.0 {
                            input(ui, "Adapter efficiency", &mut settings.efficiency, 10.0..=100.0, "%", 1);
                        }
                        if settings.idle_meter_watts == 0.0 {
                            let mut watts = settings.estimated_system_watts();
                            input(ui, "Estimated system load", &mut watts, 0.1..=500.0, " W", 1);
                            if watts != settings.estimated_system_watts() {
                                settings.system_watts = watts;
                            }
                        }
                    });
                let note = if settings.use_meter {
                    "Enter average wall-meter readings for both states. Use 0 W in the idle field to estimate idle power from system load."
                } else {
                    "Enter average wall watts with the battery idle to calibrate the system baseline. Lumina adds the battery input adjusted for adapter efficiency. A 0 W baseline uses the system load estimate."
                };
                muted(ui, note);
                muted(ui, "Shelly Gen2+ power-metering plugs use a local IPv4 address. Leave the address blank to use the selected estimate or entered reading.");
                ui.horizontal_wrapped(|ui| {
                    ui.hyperlink_to("PLN tariff table", charging::PLN_TARIFF_SOURCE);
                    ui.hyperlink_to("ESDM Oct–Dec 2026", charging::PLN_TARIFF_ANNOUNCEMENT);
                });
                muted(ui, "Energy rate only. Enter your own rate for tiered billing or taxes. Set Away to Rp 0 if you pay nothing.");
                let parsed = meter_address.trim().parse::<Ipv4Addr>().ok().filter(Ipv4Addr::is_private);
                let address_valid = meter_address.trim().is_empty() || parsed.is_some();
                if address_valid {
                    settings.meter_address = parsed;
                } else {
                    ui.label(RichText::new("Enter a private IPv4 address or clear the field.").color(theme::STATUS_ERR));
                }
                ui.horizontal(|ui| {
                    let dirty = settings != snapshot.settings;
                    apply = ui.add_enabled(dirty && address_valid, egui::Button::new(RichText::new("Save settings").color(ACCENT))).clicked();
                    discard = ui.add_enabled(dirty || meter_address != saved_meter, egui::Button::new("Discard changes")).clicked();
                });
            });
            if self.save_failed {
                ui.label(
                    RichText::new("The charging monitor could not save these settings.")
                        .color(theme::STATUS_ERR),
                );
            }
            muted(ui, "Rate and location changes apply to future readings.");
        });
        if discard {
            self.draft = None;
            self.meter_address_input = None;
            self.save_failed = false;
            return;
        }
        self.draft = (settings != snapshot.settings).then_some(settings);
        self.meter_address_input = (meter_address != saved_meter).then_some(meter_address);
        if apply {
            self.save_failed = !self
                .monitor
                .as_ref()
                .is_some_and(|monitor| monitor.save(settings));
        }
    }
}

fn card(ui: &mut Ui, content: impl FnOnce(&mut Ui)) {
    Frame::none()
        .fill(theme::CARD_BG)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .rounding(theme::CARD_ROUNDING)
        .inner_margin(Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 5.0;
            content(ui);
        });
}

fn muted(ui: &mut Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).small().color(theme::TEXT_SECONDARY));
}

fn live_card(ui: &mut Ui, snapshot: &Snapshot, pulse: Option<f32>) {
    let settings = snapshot.settings;
    let battery = snapshot.battery;
    let power = snapshot.wall_power();
    let watts = power.map(|power| power.watts);
    let connected = battery.plugged_in == Some(true);
    let state = match battery.plugged_in {
        _ if !snapshot.ready => "Reading Windows power status…",
        Some(true) if battery.charging => "AC connected · charging",
        Some(true) if battery.present == Some(true) => "AC connected · battery idle",
        Some(true) => "AC connected",
        Some(false) if battery.present == Some(true) => "On battery",
        Some(false) => "AC disconnected",
        None => "AC status unavailable",
    };
    card(ui, |ui| {
        ui.horizontal(|ui| {
            let recording =
                connected && snapshot.ready && snapshot.storage_available && settings.enabled;
            power_icon(
                ui,
                connected,
                pulse.or_else(|| recording_phase(ui, recording)),
            );
            ui.label(RichText::new(state).strong().color(if connected {
                ACCENT
            } else {
                theme::TEXT_SECONDARY
            }));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let location = if settings.away { "Away" } else { "Home" };
                let rate = format!("{location} · {}/kWh", rupiah(settings.rate()));
                theme::draw_pill_badge(
                    ui,
                    &rate,
                    theme::CLEANER_SOFT_BG,
                    theme::CLEANER_BORDER,
                    ACCENT,
                );
            });
        });
        ui.separator();
        ui.columns(2, |columns| {
            let display = watts.map_or_else(|| "— W".into(), |value| format!("{value:.1} W"));
            columns[0].label(RichText::new(display).size(35.0).strong().color(ACCENT));
            if let Some(power) = power {
                let source = match power.source {
                    WallSource::LiveMeter => "Wall power · live Shelly reading",
                    WallSource::Manual => "Wall power · entered meter reading",
                    WallSource::Calibrated => "Wall estimate · calibrated with meter",
                    WallSource::Estimated => "Wall estimate · configured system load",
                };
                muted(&mut columns[0], source);
                if power.source != WallSource::LiveMeter && settings.meter_address.is_some() {
                    muted(&mut columns[0], "Live meter unavailable · fallback active");
                }
                let (_, cost) = charging::energy_cost(power.watts, 3600.0, settings.rate());
                muted(
                    &mut columns[0],
                    format!("About {} per hour at this power", rupiah(cost)),
                );
            } else {
                muted(
                    &mut columns[0],
                    "Wall power is tracked when Windows reports an AC connection.",
                );
            }

            let right = &mut columns[1];
            if let Some(percent) = battery.percent {
                right.label(RichText::new(format!("Battery {percent}%")).strong());
                let fill = right.ctx().animate_value_with_time(
                    right.id().with("battery-fill"),
                    f32::from(percent) / 100.0,
                    right.style().animation_time,
                );
                right.add(
                    egui::ProgressBar::new(fill)
                        .fill(ACCENT)
                        .desired_height(5.0),
                );
            } else {
                muted(right, "Battery level unavailable");
            }
            if let Some(minutes) = battery.minutes_to_full() {
                let time = duration((minutes.ceil() as u64) * 60);
                let detail = watts.map_or_else(
                    || format!("About {time} to full"),
                    |watts| {
                        let (_, price) =
                            charging::energy_cost(watts, minutes * 60.0, settings.rate());
                        format!("About {time} and {} to full", rupiah(price))
                    },
                );
                right
                    .label(RichText::new(detail).small().color(theme::TEXT_SECONDARY))
                    .on_hover_text(
                        "Uses the current charging rate. Charging usually slows near full.",
                    );
            }
            if let Some((full, design)) = battery.full_wh.zip(battery.design_wh) {
                if full.is_finite() && design.is_finite() && design > 0.0 && full >= 0.0 {
                    let health = (100.0 * full / design).clamp(0.0, 100.0);
                    muted(
                        right,
                        format!("Battery capacity {full:.1} / {design:.1} Wh · {health:.0}% health"),
                    );
                }
            }
        });
        if let Some(power) = power {
            ui.separator();
            ui.columns(3, |columns| {
                let system = power
                    .system_watts
                    .map_or("Included in meter reading".to_owned(), |watts| {
                        format!("{watts:.1} W")
                    });
                reading_detail(&mut columns[0], "System at wall", system);
                let charge = if battery.charging {
                    battery
                        .charge_watts
                        .map_or("Rate unavailable".to_owned(), |watts| {
                            format!("{watts:.1} W")
                        })
                } else if battery.present == Some(false) {
                    "No battery detected".to_owned()
                } else {
                    "Battery idle".to_owned()
                };
                reading_detail(&mut columns[1], "Battery input", charge);
                reading_detail(
                    &mut columns[2],
                    "This AC session",
                    format!(
                        "{} · {}",
                        duration(snapshot.session.seconds),
                        rupiah(snapshot.session.rupiah)
                    ),
                );
                muted(&mut columns[2], energy(snapshot.session.kwh()));
            });
            power_chart(ui, snapshot);
        } else if snapshot.session.seconds > 0 {
            muted(
                ui,
                format!(
                    "Last AC session · {} · {}",
                    duration(snapshot.session.seconds),
                    rupiah(snapshot.session.rupiah)
                ),
            );
        }
        if !settings.enabled {
            muted(ui, "History recording is paused.");
        }
    });
}

fn reading_detail(ui: &mut Ui, name: &str, value: String) {
    muted(ui, name);
    ui.label(RichText::new(value).strong());
}

pub(super) fn recording_phase(ui: &Ui, active: bool) -> Option<f32> {
    if !active
        || ui.style().animation_time <= 0.0
        || ui.input(|input| input.viewport().minimized == Some(true))
    {
        return None;
    }
    let phase = ui.input(|input| (input.time % 2.8) as f32);
    if phase < 1.4 {
        ui.ctx().request_repaint_after(Duration::from_millis(90));
        Some(phase / 1.4)
    } else {
        let sleep_secs = (2.8 - phase).clamp(0.15, 1.4);
        ui.ctx()
            .request_repaint_after(Duration::from_secs_f32(sleep_secs));
        None
    }
}

fn power_icon(ui: &mut Ui, connected: bool, phase: Option<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(31.0, 31.0), Sense::hover());
    let painter = ui.painter();
    let color = if connected { ACCENT } else { theme::TEXT_MUTED };
    painter.rect_filled(rect.shrink(2.0), 9.0, theme::CLEANER_SOFT_BG);
    if let Some(phase) = phase {
        painter.circle_stroke(
            rect.center(),
            7.0 + 8.0 * phase,
            Stroke::new(1.2_f32, color.gamma_multiply((1.0 - phase) * 0.75)),
        );
    }
    let center = rect.center();
    let segments = [
        (vec2(-4.0, -2.0), vec2(-4.0, 3.0)),
        (vec2(4.0, -2.0), vec2(4.0, 3.0)),
        (vec2(-6.0, -2.0), vec2(6.0, -2.0)),
        (vec2(-4.0, 3.0), vec2(4.0, 3.0)),
        (vec2(-3.0, -2.0), vec2(-3.0, -6.0)),
        (vec2(3.0, -2.0), vec2(3.0, -6.0)),
        (vec2(0.0, 3.0), vec2(0.0, 7.0)),
    ];
    for (start, end) in segments {
        painter.line_segment([center + start, center + end], Stroke::new(1.6_f32, color));
    }
}

fn nice_watt_ceiling(raw_max: f64) -> f64 {
    if !raw_max.is_finite() || raw_max <= 0.0 {
        return 10.0;
    }
    let target = (raw_max * 1.15).max(5.0);
    const STEPS: [f64; 18] = [
        5.0, 10.0, 15.0, 20.0, 30.0, 40.0, 50.0, 75.0, 100.0, 125.0, 150.0, 200.0, 250.0, 300.0,
        400.0, 500.0, 750.0, 1000.0,
    ];
    for step in STEPS {
        if target <= step {
            return step;
        }
    }
    (target / 100.0).ceil() * 100.0
}

fn power_chart(ui: &mut Ui, snapshot: &Snapshot) {
    let mut max_w = 0.0_f64;
    let mut sum_w = 0.0_f64;
    let mut valid_count = 0usize;
    for &w in &snapshot.live_watts {
        if w.is_finite() && w >= 0.0 {
            max_w = max_w.max(w);
            sum_w += w;
            valid_count += 1;
        }
    }
    let avg_w = if valid_count > 0 {
        sum_w / valid_count as f64
    } else {
        0.0
    };

    ui.horizontal(|ui| {
        muted(ui, "Recent wall power");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if valid_count > 0 {
                muted(ui, format!("Avg {avg_w:.1} W · Peak {max_w:.1} W"));
            } else {
                muted(ui, "Peak — W");
            }
        });
    });

    let avail_w = ui.available_width().max(80.0);
    let (rect, response) = ui.allocate_exact_size(vec2(avail_w, 72.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, theme::SURFACE_ALT);
    painter.rect_stroke(rect, 6.0, Stroke::new(1.0_f32, theme::BORDER_SUBTLE));

    if valid_count < 2 {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Collecting power samples…",
            egui::FontId::proportional(11.0),
            theme::TEXT_SECONDARY,
        );
        return;
    }

    let ceiling = nice_watt_ceiling(max_w);
    let plot: Rect = Rect::from_min_max(
        pos2(rect.left() + 8.0, rect.top() + 8.0),
        pos2(rect.right() - 40.0, rect.bottom() - 8.0),
    );
    if plot.width() <= 4.0 || plot.height() <= 4.0 {
        return;
    }

    // Subtle horizontal gridlines and right-side Y-axis ticks
    let grid_col = theme::BORDER_SUBTLE.gamma_multiply(0.65);
    for (frac, label) in [
        (1.0_f32, format!("{ceiling:.0} W")),
        (0.5_f32, format!("{:.0} W", ceiling * 0.5)),
        (0.0_f32, "0 W".to_owned()),
    ] {
        let y = plot.bottom() - plot.height() * frac;
        painter.hline(plot.x_range(), y, Stroke::new(1.0_f32, grid_col));
        painter.text(
            pos2(rect.right() - 5.0, y),
            egui::Align2::RIGHT_CENTER,
            label,
            egui::FontId::proportional(9.0),
            theme::TEXT_MUTED,
        );
    }

    let n = snapshot.live_watts.len();
    let sample_x = |idx: usize| -> f32 {
        if n <= 1 {
            plot.center().x
        } else {
            plot.left() + plot.width() * (idx as f32 / (n - 1) as f32)
        }
    };
    let sample_y = |watts: f64| -> f32 {
        let ratio = if watts.is_finite() && ceiling > 0.0 {
            (watts / ceiling).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        plot.bottom() - plot.height() * ratio
    };

    // Build contiguous finite runs and draw translucent area fill + crisp polyline
    let mut run: Vec<egui::Pos2> = Vec::with_capacity(n);
    let mut last_tip: Option<egui::Pos2> = None;

    let flush_run = |pts: &mut Vec<egui::Pos2>| {
        if pts.len() >= 2 {
            let mut mesh = egui::Mesh::default();
            mesh.vertices.reserve(pts.len() * 2);
            mesh.indices.reserve((pts.len() - 1) * 6);
            let top_col = ACCENT.gamma_multiply(0.24);
            let bot_col = ACCENT.gamma_multiply(0.02);
            for (i, &pt) in pts.iter().enumerate() {
                let base = (i * 2) as u32;
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: pt,
                    uv: egui::epaint::WHITE_UV,
                    color: top_col,
                });
                mesh.vertices.push(egui::epaint::Vertex {
                    pos: pos2(pt.x, plot.bottom()),
                    uv: egui::epaint::WHITE_UV,
                    color: bot_col,
                });
                if i + 1 < pts.len() {
                    mesh.indices.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 2,
                        base + 1,
                        base + 3,
                        base + 2,
                    ]);
                }
            }
            painter.add(egui::Shape::mesh(mesh));
            painter.add(egui::Shape::line(
                std::mem::take(pts),
                Stroke::new(1.8_f32, ACCENT),
            ));
        } else {
            pts.clear();
        }
    };

    for (idx, &watts) in snapshot.live_watts.iter().enumerate() {
        if watts.is_finite() && watts >= 0.0 {
            let pt = pos2(sample_x(idx), sample_y(watts));
            run.push(pt);
            last_tip = Some(pt);
        } else {
            flush_run(&mut run);
        }
    }
    flush_run(&mut run);

    if let Some(tip) = last_tip {
        painter.circle_filled(tip, 4.5, ACCENT.gamma_multiply(0.28));
        painter.circle_filled(tip, 2.5, ACCENT);
    }

    // Interactive hover crosshair + exact sample tooltip
    let mut hovered_info: Option<(usize, f64)> = None;
    if response.hovered() {
        if let Some(pointer) = ui.ctx().pointer_hover_pos() {
            if rect.contains(pointer) && n >= 2 {
                let frac = ((pointer.x - plot.left()) / plot.width()).clamp(0.0, 1.0);
                let idx = (frac * (n - 1) as f32).round() as usize;
                if let Some(&watts) = snapshot
                    .live_watts
                    .get(idx)
                    .filter(|w| w.is_finite() && **w >= 0.0)
                {
                    let cx = sample_x(idx);
                    let cy = sample_y(watts);
                    painter.vline(
                        cx,
                        plot.y_range(),
                        Stroke::new(1.0_f32, theme::TEXT_MUTED.gamma_multiply(0.75)),
                    );
                    painter.circle_filled(pos2(cx, cy), 5.0, ACCENT.gamma_multiply(0.35));
                    painter.circle_filled(pos2(cx, cy), 2.8, ACCENT);
                    hovered_info = Some((n.saturating_sub(1 + idx), watts));
                }
            }
        }
    }

    if let Some((samples_ago, watts)) = hovered_info {
        let (_, hourly_cost) = charging::energy_cost(watts, 3600.0, snapshot.settings.rate());
        let when = if samples_ago == 0 {
            "Latest sample".to_owned()
        } else {
            format!("{samples_ago} samples ago")
        };
        response.on_hover_text(format!(
            "{when}\nWall power: {watts:.1} W\nEst. cost: {} / hr",
            rupiah(hourly_cost)
        ));
    } else {
        response.on_hover_text(format!(
            "Recent wall power ({valid_count} samples)\nAvg {avg_w:.1} W · Peak {max_w:.1} W · Scale 0–{ceiling:.0} W\nHover chart to inspect readings"
        ));
    }
}

fn cost_card(ui: &mut Ui, title: &str, totals: Totals) {
    card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                muted(ui, energy(totals.kwh()))
            });
        });
        ui.label(RichText::new(rupiah(totals.rupiah)).size(25.0).strong());
        muted(
            ui,
            format!(
                "Home {}  ·  Away {}",
                energy(totals.home_kwh),
                energy(totals.away_kwh)
            ),
        );
        let peak = if totals.seconds == 0 {
            "—".into()
        } else {
            format!("{:.1} W", totals.peak_watts)
        };
        muted(
            ui,
            format!("{} on AC  ·  Peak {peak}", duration(totals.seconds)),
        );
        muted(ui, battery_times(totals));
    });
}

fn history(ui: &mut Ui, snapshot: &Snapshot) {
    card(ui, |ui| {
        let has_away = snapshot.history.iter().any(|(_, d)| d.away_kwh > 0.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("AC power by day").strong());
            if has_away {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("Away").small().color(theme::ACCENT_LIGHT));
                    ui.label(RichText::new("■").small().color(theme::ACCENT_LIGHT));
                    ui.add_space(6.0);
                    ui.label(RichText::new("Home").small().color(ACCENT));
                    ui.label(RichText::new("■").small().color(ACCENT));
                });
            }
        });
        if snapshot.history.is_empty() {
            muted(ui, "Lumina records AC use while the charger is connected, including when the battery is idle.");
            muted(
                ui,
                "Use the Calculator to estimate a session without a live battery reading.",
            );
            return;
        }
        let max_energy = snapshot
            .history
            .iter()
            .map(|(_, d)| d.kwh())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .fold(0.0_f64, f64::max);
        for (day, totals) in &snapshot.history {
            ui.horizontal(|ui| {
                ui.label(RichText::new(day).strong());
                muted(
                    ui,
                    format!(
                        "{} on AC · {}",
                        duration(totals.seconds),
                        energy(totals.kwh())
                    ),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(rupiah(totals.rupiah)).strong());
                });
            });
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width().max(40.0), 7.0),
                egui::Sense::hover(),
            );
            let painter = ui.painter_at(rect);
            let track_fill = if response.hovered() {
                theme::CONTROL_BG_HOVER
            } else {
                theme::TRACK_BG
            };
            painter.rect_filled(rect, 3.5, track_fill);
            if max_energy > 0.0 {
                let total_kwh = totals.kwh();
                if total_kwh.is_finite() && total_kwh > 0.0 {
                    let home_ratio = (totals.home_kwh.max(0.0) / max_energy).clamp(0.0, 1.0) as f32;
                    let away_ratio = (totals.away_kwh.max(0.0) / max_energy).clamp(0.0, 1.0) as f32;
                    let home_w = (rect.width() * home_ratio).min(rect.width());
                    let away_w = (rect.width() * away_ratio).min((rect.width() - home_w).max(0.0));
                    if home_w > 0.5 {
                        let home_rect = Rect::from_min_size(rect.min, vec2(home_w, rect.height()));
                        painter.rect_filled(home_rect, 3.5, ACCENT);
                    }
                    if away_w > 0.5 {
                        let away_rect = Rect::from_min_size(
                            pos2(rect.left() + home_w, rect.top()),
                            vec2(away_w, rect.height()),
                        );
                        painter.rect_filled(away_rect, 3.5, theme::ACCENT_LIGHT);
                    }
                }
            }
            response.on_hover_text(format!(
                "{day}\nHome {} · Away {} · Peak {:.1} W\n{}",
                energy(totals.home_kwh),
                energy(totals.away_kwh),
                if totals.peak_watts.is_finite() {
                    totals.peak_watts
                } else {
                    0.0
                },
                battery_times(*totals)
            ));
        }
        muted(ui, "Shows the last 31 recorded days. Costs use the rate in effect when each reading was recorded.");
    });
}

fn battery_times(totals: Totals) -> String {
    format!(
        "{} charging  ·  {} without charging",
        duration(totals.seconds.saturating_sub(totals.idle_seconds)),
        duration(totals.idle_seconds),
    )
}

struct Calculator {
    watts: f64,
    minutes: f64,
    override_rate: bool,
    rate: f64,
}

impl Default for Calculator {
    fn default() -> Self {
        Self {
            watts: 30.0,
            minutes: 60.0,
            override_rate: false,
            rate: charging::EXAMPLE_RATE,
        }
    }
}

impl Calculator {
    fn show(&mut self, ui: &mut Ui, settings: Settings) {
        card(ui, |ui| {
            ui.label(RichText::new("Estimate plugged-in use").strong());
            muted(
                ui,
                "Enter average power at the wall and how long the charger will stay connected.",
            );
            egui::Grid::new("charging-calculator-grid")
                .num_columns(2)
                .spacing([20.0, 7.0])
                .show(ui, |ui| {
                    input(
                        ui,
                        "Average wall power",
                        &mut self.watts,
                        0.0..=1_000.0,
                        " W",
                        1,
                    );
                    input(
                        ui,
                        "Time on AC",
                        &mut self.minutes,
                        0.0..=10_080.0,
                        " min",
                        0,
                    );
                    ui.label("Electricity tariff");
                    if ui
                        .checkbox(&mut self.override_rate, "Use a custom rate")
                        .changed()
                        && self.override_rate
                    {
                        self.rate = settings.rate();
                    }
                    ui.end_row();
                    if self.override_rate {
                        input(
                            ui,
                            "Custom rate",
                            &mut self.rate,
                            0.0..=100_000.0,
                            " Rp/kWh",
                            2,
                        );
                    }
                });
            let rate = if self.override_rate {
                self.rate
            } else {
                settings.rate()
            };
            let (kwh, cost) = charging::energy_cost(self.watts, self.minutes * 60.0, rate);
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(rupiah(cost))
                        .size(24.0)
                        .strong()
                        .color(ACCENT),
                );
                muted(ui, format!("{} at {}/kWh", energy(kwh), rupiah(rate)));
            });
        });
    }
}

fn input(
    ui: &mut Ui,
    name: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    suffix: &str,
    decimals: usize,
) {
    ui.label(name);
    ui.add(
        egui::DragValue::new(value)
            .range(range)
            .suffix(suffix)
            .custom_formatter(move |value, _| format!("{value:.decimals$}").replace('.', ","))
            .custom_parser(|text| {
                let text = text.trim();
                let number = if text.contains(',') {
                    text.replace('.', "").replace(',', ".").parse().ok()
                } else {
                    text.parse().ok()
                };
                number.filter(|value: &f64| value.is_finite())
            }),
    );
    ui.end_row();
}

pub(super) fn rupiah(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "Rp 0,00".to_owned();
    }
    let cents = (value * 100.0).round() as u64;
    let whole = (cents / 100).to_string();
    let mut amount = String::from("Rp ");
    for (index, digit) in whole.bytes().enumerate() {
        if index > 0 && (whole.len() - index).is_multiple_of(3) {
            amount.push('.');
        }
        amount.push(char::from(digit));
    }
    amount.push_str(&format!(",{:02}", cents % 100));
    amount
}

fn energy(kwh: f64) -> String {
    if !kwh.is_finite() || kwh <= 0.0 {
        return "0,0000 kWh".to_owned();
    }
    if kwh < 0.001 {
        return format!("{:.3} Wh", kwh * 1000.0).replace('.', ",");
    }
    format!("{kwh:.4} kWh").replace('.', ",")
}

fn duration(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, seconds / 60 % 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatters_and_watt_ceiling_handle_nan_and_zero_safely() {
        assert_eq!(rupiah(0.0), "Rp 0,00");
        assert_eq!(rupiah(-12.5), "Rp 0,00");
        assert_eq!(rupiah(f64::NAN), "Rp 0,00");
        assert_eq!(rupiah(f64::INFINITY), "Rp 0,00");
        assert_eq!(rupiah(1444.70), "Rp 1.444,70");

        assert_eq!(energy(0.0), "0,0000 kWh");
        assert_eq!(energy(f64::NAN), "0,0000 kWh");
        assert_eq!(energy(0.0005), "0,500 Wh");

        assert_eq!(nice_watt_ceiling(0.0), 10.0);
        assert_eq!(nice_watt_ceiling(f64::NAN), 10.0);
        assert_eq!(nice_watt_ceiling(42.0), 50.0);
        assert_eq!(nice_watt_ceiling(65.0), 75.0);
    }

    #[test]
    fn power_chart_and_daily_history_render_cleanly_at_supported_widths() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        let mut snapshot = Snapshot::default();
        snapshot.ready = true;
        snapshot.battery.plugged_in = Some(true);
        snapshot.battery.charging = true;
        snapshot.battery.present = Some(true);
        snapshot.battery.percent = Some(72);
        snapshot.battery.charge_watts = Some(24.5);
        snapshot.battery.full_wh = Some(52.0);
        snapshot.battery.design_wh = Some(60.0);
        snapshot.live_watts = vec![18.5, 22.0, f64::NAN, 38.4, 41.2, 39.0, 44.5].into();
        snapshot.history = vec![
            (
                "2026-12-05".to_owned(),
                Totals {
                    seconds: 7200,
                    idle_seconds: 1800,
                    home_kwh: 0.12,
                    away_kwh: 0.04,
                    rupiah: 231.15,
                    peak_watts: 44.5,
                },
            ),
            (
                "2026-12-04".to_owned(),
                Totals {
                    seconds: 3600,
                    idle_seconds: 600,
                    home_kwh: 0.08,
                    away_kwh: 0.0,
                    rupiah: 115.58,
                    peak_watts: 35.0,
                },
            ),
        ];

        for width in [720.0, 960.0] {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 640.0));
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let avail = ui.available_width();
                        live_card(ui, &snapshot, None);
                        history(ui, &snapshot);
                        assert!(
                            ui.min_rect().width() <= avail + 1.0,
                            "charging panel overflowed at {width}: {:?}",
                            ui.min_rect()
                        );
                    });
                },
            );
        }
    }
}
