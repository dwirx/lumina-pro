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
    }

    pub fn snapshot(&self) -> Snapshot {
        self.monitor
            .as_ref()
            .map_or_else(Snapshot::default, Monitor::snapshot)
    }

    pub fn save_position(&self, panel: charging::PanelWindow, position: [f32; 2]) -> bool {
        self.monitor
            .as_ref()
            .is_some_and(|monitor| monitor.save_position(panel, position))
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let snapshot = self.snapshot();
        ui.ctx()
            .request_repaint_after(charging::CONNECTION_INTERVAL / 2);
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
                let health = (100.0 * full / design).min(100.0);
                muted(
                    right,
                    format!("Battery capacity {full:.1} / {design:.1} Wh · {health:.0}% health"),
                );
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
    ui.ctx().request_repaint_after(Duration::from_millis(100));
    let phase = ui.input(|input| (input.time % 2.8) as f32);
    (phase < 1.4).then_some(phase / 1.4)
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

fn power_chart(ui: &mut Ui, snapshot: &Snapshot) {
    let max = snapshot.live_watts.iter().copied().fold(0.0_f64, f64::max);
    ui.horizontal(|ui| {
        muted(ui, "Recent wall power");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            muted(ui, format!("Peak {max:.1} W"));
        });
    });
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 33.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, theme::SURFACE_ALT);
    if snapshot.live_watts.len() < 2 {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Collecting power samples…",
            egui::FontId::proportional(11.0),
            theme::TEXT_SECONDARY,
        );
        return;
    }
    let plot: Rect = rect.shrink(5.0);
    let points: Vec<_> = snapshot
        .live_watts
        .iter()
        .enumerate()
        .map(|(index, &watts)| {
            let fraction = index as f32 / (snapshot.live_watts.len() - 1) as f32;
            pos2(
                plot.left() + plot.width() * fraction,
                plot.bottom() - plot.height() * (watts / (max * 1.15).max(1.0)) as f32,
            )
        })
        .collect();
    if let Some(&tip) = points.last() {
        painter.circle_filled(tip, 2.5, ACCENT);
    }
    painter.add(egui::Shape::line(points, Stroke::new(1.5_f32, ACCENT)));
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
        ui.label(RichText::new("AC power by day").strong());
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
            .fold(0.0, f64::max);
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
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
            if max_energy > 0.0 {
                theme::draw_usage_bar(
                    ui.painter(),
                    rect,
                    (totals.kwh() / max_energy) as f32,
                    ACCENT,
                );
            }
            response.on_hover_text(format!(
                "Home {} · Away {} · Peak {:.1} W\n{}",
                energy(totals.home_kwh),
                energy(totals.away_kwh),
                totals.peak_watts,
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
    if kwh > 0.0 && kwh < 0.001 {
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
