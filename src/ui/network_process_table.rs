use egui::{
    pos2, vec2, Align, Layout, Rect, RichText, ScrollArea, Sense, Stroke, Ui, UiBuilder,
};

use crate::backend::apps::IconSource;
use crate::backend::network::ProcessRow;
use crate::types::format_bytes;

use super::{rate, theme, DOWN, UP};

const ROW_HEIGHT: f32 = 44.0;
const HEADER_HEIGHT: f32 = 32.0;
const CELL_PADDING: f32 = 12.0;

struct Columns {
    width: f32,
    name: f32,
    metric: f32,
}

impl Columns {
    fn new(width: f32) -> Self {
        let name = width * 0.40;
        Self {
            width,
            name,
            metric: (width - name) * 0.25,
        }
    }

    fn edge(&self, index: usize) -> f32 {
        if index == 0 {
            0.0
        } else {
            self.name + (index - 1) as f32 * self.metric
        }
    }

    fn cell(&self, row: Rect, index: usize) -> Rect {
        Rect::from_min_max(
            pos2(row.left() + self.edge(index) + CELL_PADDING, row.top()),
            pos2(
                row.left() + self.edge(index + 1) - CELL_PADDING,
                row.bottom(),
            ),
        )
    }

    fn divide_rates_and_totals(&self, ui: &Ui, band: Rect) {
        ui.painter().vline(
            band.left() + self.edge(3),
            (band.top() + 5.0)..=(band.bottom() - 5.0),
            Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
        );
    }
}

pub(super) fn show_process_table(
    ui: &mut Ui,
    rows: &[&ProcessRow],
    running: bool,
    footer_height: f32,
) {
    // The same geometry is used for the header and every virtual row. The
    // dedicated scrollbar gutter is outside the last column, even on hover.
    ui.scope(|ui| {
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        ui.spacing_mut().item_spacing.y = 0.0;
        let gutter = ui.spacing().scroll.allocated_width();
        let columns = Columns::new((ui.available_width() - gutter).max(0.0));
        let (header, _) =
            ui.allocate_exact_size(vec2(columns.width, HEADER_HEIGHT), Sense::hover());
        show_header(ui, header, &columns);
        ui.add_space(2.0);
        let height = (ui.available_height() - footer_height).max(0.0);
        ScrollArea::vertical()
            .id_salt("network-process-list")
            .max_height(height)
            .min_scrolled_height(0.0)
            .auto_shrink([false, true])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .show_rows(ui, ROW_HEIGHT, rows.len(), |ui, range| {
                for index in range {
                    let (rect, response) =
                        ui.allocate_exact_size(vec2(columns.width, ROW_HEIGHT), Sense::hover());
                    let fill = if response.hovered() {
                        theme::CARD_BG_HOVER
                    } else if index.is_multiple_of(2) {
                        theme::SURFACE_ALT
                    } else {
                        theme::CARD_BG
                    };
                    ui.painter().rect_filled(rect, 0.0, fill);
                    ui.painter().hline(
                        rect.x_range(),
                        rect.bottom(),
                        Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
                    );
                    columns.divide_rates_and_totals(ui, rect);
                    show_row(ui, rect, &columns, rows[index], running);
                }
            });
    });
}

fn show_header(ui: &mut Ui, rect: Rect, columns: &Columns) {
    ui.painter().rect_filled(rect, 7.0, theme::CONTROL_BG);
    columns.divide_rates_and_totals(ui, rect);
    for (index, text) in [
        "Application",
        "Download/s",
        "Upload/s",
        "Downloaded",
        "Uploaded",
    ]
    .into_iter()
    .enumerate()
    {
        let color = match index {
            1 => DOWN,
            2 => UP,
            _ => theme::TEXT_SECONDARY,
        };
        cell_label(
            ui,
            columns.cell(rect, index),
            RichText::new(text).size(11.0).strong().color(color),
            index != 0,
        );
    }
}

fn show_row(ui: &mut Ui, rect: Rect, columns: &Columns, row: &ProcessRow, running: bool) {
    show_identity(ui, columns.cell(rect, 0), row);
    let values = [
        (
            rate(running.then_some(row.rate.down)),
            if running { DOWN } else { theme::TEXT_MUTED },
        ),
        (
            rate(running.then_some(row.rate.up)),
            if running { UP } else { theme::TEXT_MUTED },
        ),
        (format_bytes(row.captured.down), theme::TEXT_PRIMARY),
        (format_bytes(row.captured.up), theme::TEXT_PRIMARY),
    ];
    for (index, (value, color)) in values.into_iter().enumerate() {
        cell_label(
            ui,
            columns.cell(rect, index + 1),
            RichText::new(&value).size(11.5).monospace().color(color),
            true,
        )
        .on_hover_text(value);
    }
}

fn show_identity(ui: &mut Ui, rect: Rect, row: &ProcessRow) {
    let tile = Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), vec2(30.0, 30.0));
    ui.painter().rect_filled(tile, 7.0, theme::CONTROL_BG);
    let source = row
        .executable
        .as_ref()
        .map(|path| IconSource::File(path.clone(), 0));
    super::super::app_icons::paint(ui, tile.shrink(2.0), &row.name, source.as_ref());

    let label_rect = Rect::from_min_max(pos2(tile.right() + 9.0, rect.top()), rect.right_bottom());
    let mut labels = ui.new_child(
        UiBuilder::new()
            .max_rect(label_rect)
            .layout(Layout::top_down(Align::Min).with_main_align(Align::Center)),
    );
    labels.set_clip_rect(ui.clip_rect().intersect(label_rect));
    labels.spacing_mut().item_spacing.y = 1.0;
    let tooltip = row
        .executable
        .as_ref()
        .map_or_else(|| row.name.clone(), |path| path.display().to_string());
    labels
        .add(
            egui::Label::new(
                RichText::new(&row.name)
                    .size(12.0)
                    .strong()
                    .color(theme::TEXT_PRIMARY),
            )
            .truncate()
            .selectable(false),
        )
        .on_hover_text(tooltip);
    labels.label(
        RichText::new(format!("PID {}", row.pid))
            .size(10.5)
            .color(theme::TEXT_SECONDARY),
    );
}

fn cell_label(ui: &mut Ui, rect: Rect, text: RichText, trailing: bool) -> egui::Response {
    let layout = if trailing {
        Layout::right_to_left(Align::Center)
    } else {
        Layout::left_to_right(Align::Center)
    };
    let mut cell = ui.new_child(UiBuilder::new().max_rect(rect).layout(layout));
    cell.set_clip_rect(ui.clip_rect().intersect(rect));
    cell.add(egui::Label::new(text).truncate().selectable(false))
}
