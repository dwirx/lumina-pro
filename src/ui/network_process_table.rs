use egui::{
    pos2, vec2, Align, Color32, Layout, Rect, RichText, ScrollArea, Sense, Shape, Stroke, Ui,
    UiBuilder,
};

use crate::backend::apps::IconSource;
use crate::backend::network::ProcessRow;
use crate::types::format_bytes;

use super::{rate, theme, DOWN, UP};

const ROW_HEIGHT: f32 = 44.0;
const HEADER_HEIGHT: f32 = 32.0;
const CELL_PADDING: f32 = 12.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ProcessSortColumn {
    Application,
    #[default]
    DownloadRate,
    UploadRate,
    Downloaded,
    Uploaded,
}

impl ProcessSortColumn {
    const ALL: [Self; 5] = [
        Self::Application,
        Self::DownloadRate,
        Self::UploadRate,
        Self::Downloaded,
        Self::Uploaded,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Application => "Application",
            Self::DownloadRate => "Download/s",
            Self::UploadRate => "Upload/s",
            Self::Downloaded => "Downloaded",
            Self::Uploaded => "Uploaded",
        }
    }

    fn default_descending(self) -> bool {
        !matches!(self, Self::Application)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ProcessSort {
    pub(super) column: ProcessSortColumn,
    pub(super) descending: bool,
}

impl Default for ProcessSort {
    fn default() -> Self {
        Self {
            column: ProcessSortColumn::DownloadRate,
            descending: true,
        }
    }
}

impl ProcessSort {
    pub(super) fn toggle(&mut self, column: ProcessSortColumn) {
        if self.column == column {
            self.descending = !self.descending;
        } else {
            self.column = column;
            self.descending = column.default_descending();
        }
    }

    pub(super) fn compare(self, a: &ProcessRow, b: &ProcessRow) -> std::cmp::Ordering {
        let primary = match self.column {
            ProcessSortColumn::Application => {
                a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase())
            }
            ProcessSortColumn::DownloadRate => a.rate.down.cmp(&b.rate.down),
            ProcessSortColumn::UploadRate => a.rate.up.cmp(&b.rate.up),
            ProcessSortColumn::Downloaded => a.captured.down.cmp(&b.captured.down),
            ProcessSortColumn::Uploaded => a.captured.up.cmp(&b.captured.up),
        };
        let ordered = if self.descending {
            primary.reverse()
        } else {
            primary
        };
        ordered
            .then_with(|| {
                let a_total = a.rate.down.saturating_add(a.rate.up);
                let b_total = b.rate.down.saturating_add(b.rate.up);
                b_total.cmp(&a_total)
            })
            .then_with(|| {
                let a_cap = a.captured.down.saturating_add(a.captured.up);
                let b_cap = b.captured.down.saturating_add(b.captured.up);
                b_cap.cmp(&a_cap)
            })
            .then_with(|| a.pid.cmp(&b.pid))
    }
}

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

    fn raw_cell(&self, row: Rect, index: usize) -> Rect {
        let left = row.left() + self.edge(index);
        let right = (row.left() + self.edge(index + 1)).max(left);
        Rect::from_min_max(pos2(left, row.top()), pos2(right, row.bottom()))
    }

    fn cell(&self, row: Rect, index: usize) -> Rect {
        let left = row.left() + self.edge(index) + CELL_PADDING;
        let right = (row.left() + self.edge(index + 1) - CELL_PADDING).max(left);
        Rect::from_min_max(pos2(left, row.top()), pos2(right, row.bottom()))
    }

    fn divide_rates_and_totals(&self, ui: &Ui, band: Rect) {
        ui.painter().vline(
            band.left() + self.edge(3),
            (band.top() + 5.0)..=(band.bottom() - 5.0),
            Stroke::new(1.0_f32, theme::BORDER_SUBTLE),
        );
    }
}

#[cfg(test)]
pub(super) fn show_process_table(
    ui: &mut Ui,
    rows: &[&ProcessRow],
    running: bool,
    footer_height: f32,
) {
    show_process_table_sortable(ui, rows, running, footer_height, None);
}

pub(super) fn show_process_table_sortable(
    ui: &mut Ui,
    rows: &[&ProcessRow],
    running: bool,
    footer_height: f32,
    sort: Option<&mut ProcessSort>,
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
        show_header(ui, header, &columns, sort);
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
                    let Some(row) = rows.get(index) else {
                        continue;
                    };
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
                    show_row(ui, rect, &columns, row, running);
                }
            });
    });
}

fn show_header(
    ui: &mut Ui,
    rect: Rect,
    columns: &Columns,
    mut sort: Option<&mut ProcessSort>,
) {
    ui.painter().rect_filled(rect, 7.0, theme::CONTROL_BG);
    columns.divide_rates_and_totals(ui, rect);
    for (index, column) in ProcessSortColumn::ALL.into_iter().enumerate() {
        let color = match column {
            ProcessSortColumn::DownloadRate => DOWN,
            ProcessSortColumn::UploadRate => UP,
            _ => theme::TEXT_SECONDARY,
        };
        let raw = columns.raw_cell(rect, index);
        let cell_rect = columns.cell(rect, index);
        let is_active = sort.as_ref().is_some_and(|s| s.column == column);

        if let Some(active_sort) = sort.as_deref_mut() {
            let interact = ui.interact(raw, ui.id().with(("net-proc-col", index)), Sense::click());
            if interact.hovered() {
                ui.painter()
                    .rect_filled(raw.shrink(1.0), 5.0, theme::CONTROL_BG_HOVER);
            }
            if interact.clicked() {
                active_sort.toggle(column);
            }
            let _ = interact.on_hover_ui(|ui| {
                ui.label(
                    RichText::new(format!("Sort by {}", column.label()))
                        .size(11.0)
                        .color(theme::TEXT_SECONDARY),
                );
            });
        }

        let label_resp = cell_label(
            ui,
            cell_rect,
            RichText::new(column.label()).size(11.0).strong().color(color),
            index != 0,
        );

        // Draw a crisp vector sort triangle without altering label text or right-edge alignment.
        if is_active {
            if let Some(active_sort) = sort.as_ref() {
                let arrow_center = if index == 0 {
                    pos2(
                        (label_resp.rect.right() + 7.0).min(cell_rect.right() - 3.0),
                        rect.center().y,
                    )
                } else {
                    pos2(
                        (label_resp.rect.left() - 7.0).max(cell_rect.left() + 3.0),
                        rect.center().y,
                    )
                };
                draw_sort_arrow(ui.painter(), arrow_center, active_sort.descending, color);
                ui.painter().hline(
                    (raw.left() + 6.0)..=(raw.right() - 6.0),
                    rect.bottom() - 1.0,
                    Stroke::new(1.5_f32, color.gamma_multiply(0.7)),
                );
            }
        }
    }
}

fn draw_sort_arrow(painter: &egui::Painter, center: egui::Pos2, descending: bool, color: Color32) {
    let points = if descending {
        vec![
            pos2(center.x - 3.0, center.y - 1.5),
            pos2(center.x + 3.0, center.y - 1.5),
            pos2(center.x, center.y + 2.5),
        ]
    } else {
        vec![
            pos2(center.x - 3.0, center.y + 1.5),
            pos2(center.x + 3.0, center.y + 1.5),
            pos2(center.x, center.y - 2.5),
        ]
    };
    painter.add(Shape::convex_polygon(points, color, Stroke::NONE));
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
        .on_hover_ui(|ui| {
            ui.label(RichText::new(&value).monospace().size(11.5));
        });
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

    let label_left = (tile.right() + 9.0).min(rect.right());
    let label_rect = Rect::from_min_max(pos2(label_left, rect.top()), rect.right_bottom());
    let mut labels = ui.new_child(
        UiBuilder::new()
            .max_rect(label_rect)
            .layout(Layout::top_down(Align::Min).with_main_align(Align::Center)),
    );
    labels.set_clip_rect(ui.clip_rect().intersect(label_rect));
    labels.spacing_mut().item_spacing.y = 1.0;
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
        .on_hover_ui(|ui| {
            if let Some(path) = &row.executable {
                ui.label(RichText::new(path.display().to_string()).size(11.0));
            } else {
                ui.label(RichText::new(&row.name).size(11.0));
            }
        });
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
