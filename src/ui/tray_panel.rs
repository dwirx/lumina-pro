use super::*;
use crate::backend::activity;
use crate::backend::charging::PowerSourceKind;
use crate::ui::charging_panel::{compact_rupiah, power_source_colors, recording_phase, rupiah};
use std::sync::atomic::Ordering;

fn tile() -> Frame {
    Frame::none()
        .fill(Color32::from_rgb(34, 41, 52))
        .rounding(8.0)
        .inner_margin(Margin::symmetric(9.0, 6.0))
}

fn caption(ui: &mut Ui, text: impl Into<String>) -> egui::Response {
    ui.add(
        egui::Label::new(
            RichText::new(text.into())
                .size(11.0)
                .color(theme::TEXT_SECONDARY),
        )
        .truncate(),
    )
}

pub(super) fn headroom(s: &StatusSnapshot) -> Option<u8> {
    let cpu = s.cpu_percent?;
    let memory = memory_percent(s)?;
    Some((100.0 - (cpu + memory) * 0.5).clamp(0.0, 100.0).round() as u8)
}

fn compare_top_process(a: &ProcessStats, b: &ProcessStats) -> std::cmp::Ordering {
    match (b.cpu_percent, a.cpu_percent) {
        (Some(bc), Some(ac)) => {
            let bc = if bc.is_finite() { bc } else { -1.0 };
            let ac = if ac.is_finite() { ac } else { -1.0 };
            bc.total_cmp(&ac)
        }
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (None, None) => std::cmp::Ordering::Equal,
    }
    .then_with(|| b.memory_bytes.cmp(&a.memory_bytes))
    .then_with(|| a.pid.cmp(&b.pid))
}

fn top_n_process_indices(processes: &[ProcessStats], limit: usize) -> Vec<usize> {
    if processes.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut indices: Vec<usize> = (0..processes.len()).collect();
    if indices.len() > limit {
        indices.select_nth_unstable_by(limit, |&a, &b| {
            compare_top_process(&processes[a], &processes[b])
        });
        indices.truncate(limit);
    }
    indices.sort_unstable_by(|&a, &b| compare_top_process(&processes[a], &processes[b]));
    indices
}

impl StatusTab {
    pub(super) fn tray_contents(
        &mut self,
        ui: &mut Ui,
        close: &mut bool,
        expand: &mut bool,
        toggle: &mut bool,
        screen: &mut bool,
    ) {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        let snapshot = self.snapshot.as_ref();
        ui.horizontal(|ui| {
            panel_grip(ui, compact_id(), "Drag to move the tray panel");
            ui.heading(
                RichText::new(
                    snapshot
                        .and_then(headroom)
                        .map_or_else(|| "—".into(), |n| format!("{n}%")),
                )
                .size(25.0)
                .strong()
                .color(theme::CLEANER_ACCENT_LIGHT),
            );
            ui.label("Headroom").on_hover_text(
                "Average of available CPU and memory percentages in the latest sample.",
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                *close |= ui.small_button("Close").clicked();
                self.show_freshness(ui);
            });
        });
        if let Some(s) = snapshot {
            caption(
                ui,
                format!("{}  ·  {} logical CPUs", s.cpu_name, s.cpu_count),
            );
            caption(
                ui,
                format!(
                    "{}  ·  Up {}h {:02}m",
                    s.os_name,
                    s.uptime_secs / 3600,
                    (s.uptime_secs / 60) % 60
                ),
            );
        }
        ui.add_space(2.0);
        let charging = self.charging.cached_snapshot().clone();
        ui.ctx()
            .request_repaint_after(crate::backend::charging::CONNECTION_INTERVAL);
        tile().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let breakdown = charging.power_breakdown();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Power cost")
                        .strong()
                        .color(theme::CLEANER_ACCENT_LIGHT),
                );
                if charging.battery.plugged_in == Some(true)
                    && charging.settings.enabled
                    && charging.storage_available
                {
                    let (dot, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                    ui.painter()
                        .circle_filled(dot.center(), 2.5, theme::CLEANER_ACCENT_LIGHT);
                    if let Some(phase) = recording_phase(ui, true) {
                        ui.painter().circle_stroke(
                            dot.center(),
                            2.5 + 3.0 * phase,
                            Stroke::new(
                                1.0_f32,
                                theme::CLEANER_ACCENT_LIGHT.gamma_multiply(1.0 - phase),
                            ),
                        );
                    }
                }
                if let Some(b) = breakdown {
                    let (bg, bdr, fg) = power_source_colors(b.source);
                    theme::draw_pill_badge(ui, b.source.label(), bg, bdr, fg);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Details").clicked() {
                        self.show_charging = true;
                        *expand = true;
                    }
                });
            });
            let (watts_text, rate_hint) = match breakdown {
                Some(b) if b.source == PowerSourceKind::OnBattery => (
                    if b.battery_discharge_watts > 0.05 {
                        format!("{:.1} W DC", b.battery_discharge_watts)
                    } else {
                        "On battery".to_owned()
                    },
                    format!("Today {}", rupiah(charging.today.rupiah)),
                ),
                Some(b) => {
                    let hr = if charging.live_cost_per_hour > 0.0 {
                        charging.live_cost_per_hour
                    } else {
                        b.hourly_cost(charging.settings.rate())
                    };
                    (
                        format!("{:.1} W", b.wall_watts),
                        format!(
                            "{}/hr · Today {}",
                            compact_rupiah(hr),
                            compact_rupiah(charging.today.rupiah)
                        ),
                    )
                }
                None => (
                    "— W".to_owned(),
                    format!("Today {}", rupiah(charging.today.rupiah)),
                ),
            };
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(watts_text)
                        .size(20.0)
                        .strong()
                        .color(theme::TEXT_PRIMARY),
                );
                caption(ui, rate_hint);
            });
            let (battery, detail) = metric_text(snapshot, 5);
            let battery = charging
                .battery
                .percent
                .map_or(battery, |percent| format!("{percent}%"));
            let footer = if charging.projected_monthly_cost > 0.0 {
                format!(
                    "Battery {battery} · Est. {}/mo",
                    compact_rupiah(charging.projected_monthly_cost)
                )
            } else {
                format!("Battery {battery}")
            };
            caption(ui, footer).on_hover_text(detail);
        });
        for row in [[0, 1], [2, 6], [4, 3]] {
            ui.columns(2, |columns| {
                for (col, index) in columns.iter_mut().zip(row) {
                    tile().show(col, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.set_min_height(77.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        let (label, color) = if index == 6 {
                            ("Free space", STATUS_ACCENT)
                        } else {
                            METRICS[index]
                        };
                        ui.label(RichText::new(label).size(12.0).color(color).strong());
                        if index == 6 {
                            let space = snapshot.and_then(|s| s.system_drive);
                            ui.label(
                                RichText::new(
                                    space
                                        .map_or_else(|| "—".into(), |(free, _)| format_bytes(free)),
                                )
                                .size(20.0)
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                            );
                            let used = space.map(|(free, total)| 1.0 - free as f32 / total as f32);
                            ui.add_space(7.0);
                            ui.add(
                                egui::ProgressBar::new(used.unwrap_or_default())
                                    .desired_height(5.0)
                                    .fill(STATUS_ACCENT),
                            );
                            ui.add_space(6.0);
                            caption(
                                ui,
                                space.map_or_else(
                                    || "System drive unavailable".into(),
                                    |(_, total)| {
                                        format!(
                                            "{} total · {:.0}% used",
                                            format_bytes(total),
                                            used.unwrap_or_default() * 100.0
                                        )
                                    },
                                ),
                            );
                        } else {
                            let (value, detail) = metric_text(snapshot, index);
                            let (value, detail) = match (snapshot, index) {
                                (Some(s), 0) if s.cpu_mhz > 0 => (
                                    value,
                                    format!(
                                        "{} threads · {:.2} GHz",
                                        s.cpu_count,
                                        s.cpu_mhz as f64 / 1000.0
                                    ),
                                ),
                                (Some(s), 1) if !s.display_adapter.is_empty() => {
                                    (value, format!("Display: {}", s.display_adapter))
                                }
                                (Some(s), 3) => (
                                    percent(s.disk_busy),
                                    format!(
                                        "R {} · W {}",
                                        rate(s.disk_read_per_sec),
                                        rate(s.disk_write_per_sec)
                                    ),
                                ),
                                (Some(s), 4) => (
                                    value,
                                    format!(
                                        "↑ {} · {}",
                                        rate(s.network_up_per_sec),
                                        s.network_label
                                    ),
                                ),
                                _ => (value, detail),
                            };
                            ui.label(
                                RichText::new(value)
                                    .size(20.0)
                                    .strong()
                                    .color(theme::TEXT_PRIMARY),
                            );
                            self.draw_history(ui, if index == 3 { 8 } else { index }, color);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&detail)
                                        .size(10.0)
                                        .color(theme::TEXT_SECONDARY),
                                )
                                .truncate(),
                            )
                            .on_hover_text(detail);
                        }
                    });
                }
            });
        }
        let mut picked = None;
        if let Some(sample) = self.snapshot.as_ref() {
            if self.cached_top5_gen != self.snapshot_generation
                || self.cached_top5_indices.len() > sample.processes.len()
            {
                self.cached_top5_indices = top_n_process_indices(&sample.processes, 5);
                self.cached_top5_gen = self.snapshot_generation;
            }
        } else {
            self.cached_top5_indices.clear();
            self.cached_top5_gen = 0;
        }
        let snapshot = self.snapshot.as_ref();
        tile().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let numeric_width = 63.0;
            let name_width = (ui.available_width()
                - 2.0 * (numeric_width + ui.spacing().item_spacing.x))
                .max(50.0);
            ui.horizontal(|ui| {
                ui.add_sized(
                    [name_width, 18.0],
                    egui::Label::new(RichText::new("Top processes").strong()).halign(Align::Min),
                );
                for label in ["Memory", "CPU"] {
                    ui.add_sized(
                        [numeric_width, 18.0],
                        egui::Label::new(RichText::new(label).small()).halign(Align::Max),
                    );
                }
            });
            if let Some(sample) = snapshot {
                for &idx in &self.cached_top5_indices {
                    let Some(proc) = sample.processes.get(idx) else {
                        continue;
                    };
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(name_width, 20.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let source = proc
                                    .executable
                                    .as_ref()
                                    .map(|p| crate::backend::apps::IconSource::File(p.clone(), 0));
                                super::super::app_icons::show(
                                    ui,
                                    16.0,
                                    &proc.name,
                                    source.as_ref(),
                                );
                                let name = ui.add_sized(
                                    [ui.available_width(), 20.0],
                                    egui::Button::new(&proc.name).frame(false).truncate(),
                                );
                                if name
                                    .on_hover_text(format!("{} · PID {}", proc.name, proc.pid))
                                    .clicked()
                                {
                                    picked = Some(proc.clone());
                                }
                            },
                        );
                        for value in [format_bytes(proc.memory_bytes), percent(proc.cpu_percent)] {
                            ui.add_sized(
                                [numeric_width, 20.0],
                                egui::Label::new(value).halign(Align::Max),
                            );
                        }
                    });
                }
            }
            if snapshot.map(|s| s.processes.is_empty()).unwrap_or(true) {
                caption(ui, "Waiting for process data…");
            }
        });
        if let Some(process) = picked {
            self.process_inspector.open(ui.ctx(), process, false);
            self.show_charging = false;
            *expand = true;
        }
        ui.horizontal_wrapped(|ui| {
            *toggle = self.power_button(ui);
            *screen = ui.button("Clean Screen").clicked();
            if ui
                .button("Open Lumina Pro")
                .on_hover_text("Restore and focus the main Lumina Pro window")
                .clicked()
            {
                self.show_charging = false;
                *expand = true;
            }
        });
        if self.power_error {
            caption(ui, "Windows could not change the display power request.");
        }
        tile().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            caption(ui, "This session");
            ui.columns(3, |cols| {
                for (col, (value, label)) in cols.iter_mut().zip([
                    (
                        format_bytes(activity::CLEANED_BYTES.load(Ordering::Relaxed)),
                        "Cleaned",
                    ),
                    (
                        activity::REMOVED_APPS.load(Ordering::Relaxed).to_string(),
                        "Uninstalled",
                    ),
                    (
                        activity::OPTIMIZATIONS.load(Ordering::Relaxed).to_string(),
                        "Optimized",
                    ),
                ]) {
                    col.strong(value);
                    caption(col, label);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headroom_requires_cpu_and_memory_samples() {
        let mut sample = StatusSnapshot::default();
        assert_eq!(headroom(&sample), None);
        sample.cpu_percent = Some(20.0);
        sample.memory_used = Some(60);
        sample.memory_total = Some(100);
        assert_eq!(headroom(&sample), Some(60));
        sample.memory_total = Some(0);
        assert_eq!(headroom(&sample), None);
    }

    #[test]
    fn top_processes_order_is_total_and_nan_safe() {
        let mk = |pid: u32, cpu: Option<f32>, mem: u64| ProcessStats {
            pid,
            name: format!("proc-{pid}"),
            cpu_percent: cpu,
            memory_bytes: mem,
            executable: None,
            parent_pid: None,
            started_at: None,
        };
        let list = vec![
            mk(1, Some(f32::NAN), 500),
            mk(2, None, 900),
            mk(3, Some(12.5), 100),
            mk(4, Some(42.0), 200),
            mk(5, Some(12.5), 300),
            mk(6, Some(f32::INFINITY), 1_000),
            mk(7, Some(3.0), 50),
        ];
        let top5 = top_n_process_indices(&list, 5);
        assert_eq!(top5.len(), 5);
        // 42.0% first, then 12.5% (300 MB before 100 MB), then 3.0%.
        assert_eq!(list[top5[0]].pid, 4);
        assert_eq!(list[top5[1]].pid, 5);
        assert_eq!(list[top5[2]].pid, 3);
        assert_eq!(list[top5[3]].pid, 7);
    }
}
