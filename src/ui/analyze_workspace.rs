//! Drive overview and folder browsing for the Analyze workspace.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use egui::{
    pos2, vec2, Align, Align2, Color32, Context, CursorIcon, FontId, Frame, Layout, Margin, Pos2,
    Rect, Response, RichText, ScrollArea, Sense, Stroke, Ui, WidgetInfo, WidgetType,
};

use super::{
    build_breadcrumbs, format_count, is_safe_to_recycle, open_path_feedback, parent_within_root,
    paths_match_case_insensitive, theme, AnalyzeTools, WizTreeFeedback, WizTreeOutcome,
    WizTreeSubTab, WizTreeViewState,
};
use crate::types::{format_bytes, DiskEntry, FileCategory, FileSearchItem};
use crate::ui::treemap::{compute_squarified_treemap_cached, file_category_color, TreemapItem};

const MAP_ITEMS: usize = 9;
const ROW_HEIGHT: f32 = 40.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RootView {
    Map,
    List,
    Smaller,
}

#[derive(Clone, Copy)]
struct Item<'a> {
    name: &'a str,
    path: &'a Path,
    bytes: u64,
    modified: u64,
    folder: bool,
    category: FileCategory,
}

impl<'a> From<&'a DiskEntry> for Item<'a> {
    fn from(entry: &'a DiskEntry) -> Self {
        Self {
            name: &entry.name,
            path: &entry.path,
            bytes: entry.size_bytes,
            modified: entry.modified_unix,
            folder: entry.is_dir,
            category: entry.category,
        }
    }
}

impl<'a> From<&'a FileSearchItem> for Item<'a> {
    fn from(entry: &'a FileSearchItem) -> Self {
        Self {
            name: &entry.name,
            path: &entry.path,
            bytes: entry.size_bytes,
            modified: entry.modified_unix,
            folder: false,
            category: entry.category,
        }
    }
}

enum Action {
    Folder(PathBuf),
    Inspect(PathBuf),
    Explorer(PathBuf),
    Copy(PathBuf),
    Recycle(PathBuf),
    SmallerItems,
}

impl Item<'_> {
    fn activate(self) -> Action {
        if self.folder {
            Action::Folder(self.path.to_path_buf())
        } else {
            Action::Inspect(self.path.to_path_buf())
        }
    }

    fn accent(self) -> Color32 {
        if self.folder {
            theme::CLEANER_ACCENT_LIGHT.lerp_to_gamma(file_category_color(self.category), 0.28)
        } else {
            file_category_color(self.category)
        }
    }
}

pub(super) fn render_map_workspace(
    ui: &mut Ui,
    ctx: &Context,
    state: &mut WizTreeViewState,
    outcome: &mut WizTreeOutcome,
) {
    let Some(root) = state.disk_tree.as_ref().map(|tree| tree.root().to_owned()) else {
        return;
    };
    if state.active_tab == WizTreeSubTab::FileTypes {
        state.active_tab = WizTreeSubTab::TreeView;
    }
    if let Some(destination) = breadcrumbs(ui, &state.current_dir, &root) {
        state.active_tab = WizTreeSubTab::TreeView;
        state.set_current_dir(destination);
    }
    let at_root = paths_match_case_insensitive(&state.current_dir, &root);
    header(ui, state, at_root);

    let largest = state.active_tab == WizTreeSubTab::FileView;
    if largest {
        state.ensure_file_search_cache();
    } else {
        state.ensure_children_cache();
    }
    let visible: Vec<_> = if largest {
        state
            .cached_file_results
            .iter()
            .filter(|item| !state.is_recycled(&item.path))
            .map(Item::from)
            .collect()
    } else {
        state
            .cached_children
            .iter()
            .filter(|item| !state.is_recycled(&item.path))
            .map(Item::from)
            .collect()
    };
    let map = !largest && at_root && state.root_view == RootView::Map;
    let smaller = !largest && at_root && state.root_view == RootView::Smaller;
    let list = if smaller {
        visible.get(MAP_ITEMS..).unwrap_or_default()
    } else {
        &visible
    };
    let list_title = if largest {
        "Largest files"
    } else if smaller {
        "Smaller items"
    } else {
        "Folder contents"
    };
    let ready = !state.is_scanning() && !state.analyze_tools.busy();
    let selected = state.selected_path.as_deref();
    let mut action = None;
    let height = ui.available_height().max(0.0);
    if height < ROW_HEIGHT {
        return;
    }
    ui.horizontal_top(|ui| {
        let gap = ui.spacing().item_spacing.x;
        let side = (ui.available_width() * 0.27).clamp(160.0, 295.0);
        let width = (ui.available_width() - side - gap).max(0.0);
        ui.allocate_ui_with_layout(vec2(side, height), Layout::top_down(Align::Min), |ui| {
            ui.set_width(side);
            sidebar(
                ui,
                height,
                &visible,
                map,
                largest,
                selected,
                ready,
                &mut action,
            );
        });
        ui.allocate_ui_with_layout(vec2(width, height), Layout::top_down(Align::Min), |ui| {
            ui.set_width(width);
            if map {
                drive_map(ui, height, &visible, selected, ready, &mut action);
            } else {
                folder_list(
                    ui,
                    height,
                    list,
                    selected,
                    ready,
                    state.select_items.then_some(&mut state.analyze_tools),
                    (&state.current_dir, list_title),
                    &mut action,
                );
            }
        });
    });
    match action {
        Some(Action::Folder(path))
            if state
                .disk_tree
                .as_ref()
                .is_some_and(|tree| tree.has_directory(&path)) =>
        {
            state.active_tab = WizTreeSubTab::TreeView;
            state.set_current_dir(path);
        }
        Some(Action::Inspect(path)) => state.selected_path = Some(path),
        Some(Action::Explorer(path)) => outcome.feedback = Some(open_path_feedback(&path)),
        Some(Action::Copy(path)) => {
            ctx.copy_text(path.display().to_string());
            outcome.feedback = Some(WizTreeFeedback::Info("Path copied".into()));
        }
        Some(Action::Recycle(path)) if ready => state.confirm_recycle_path = Some(path),
        Some(Action::SmallerItems) => state.root_view = RootView::Smaller,
        _ => {}
    }
}

fn breadcrumbs(ui: &mut Ui, current: &Path, root: &Path) -> Option<PathBuf> {
    let mut destination = None;
    ui.horizontal(|ui| {
        let parent = parent_within_root(current, root);
        if ui
            .add_enabled(parent.is_some(), egui::Button::new("‹ Up"))
            .clicked()
        {
            destination = parent;
        }
        ScrollArea::horizontal()
            .id_salt("analyze_workspace_path")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let crumbs = build_breadcrumbs(current, root);
                    let last = crumbs.len() - 1;
                    for (index, (name, path)) in crumbs.into_iter().enumerate() {
                        if index > 0 {
                            ui.weak("›");
                        }
                        if index == last {
                            ui.strong(name).on_hover_text(path.display().to_string());
                        } else if ui
                            .button(name)
                            .on_hover_text(path.display().to_string())
                            .clicked()
                        {
                            destination = Some(path);
                        }
                    }
                });
            });
    });
    destination
}

fn header(ui: &mut Ui, state: &mut WizTreeViewState, at_root: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(
            &mut state.active_tab,
            WizTreeSubTab::TreeView,
            "This folder",
        );
        ui.selectable_value(
            &mut state.active_tab,
            WizTreeSubTab::FileView,
            "Largest files",
        );
        if state.active_tab == WizTreeSubTab::TreeView && at_root {
            let map = state.root_view == RootView::Map;
            if ui
                .button(if map { "Show list" } else { "Show map" })
                .clicked()
            {
                state.root_view = if map { RootView::List } else { RootView::Map };
            }
            if state.root_view == RootView::Smaller && ui.button("Show all items").clicked() {
                state.root_view = RootView::List;
            }
        }
        let largest = state.active_tab == WizTreeSubTab::FileView;
        if largest || !at_root || state.root_view != RootView::Map {
            ui.toggle_value(&mut state.select_items, "Select items");
        }
        if largest {
            ui.add(
                egui::TextEdit::singleline(&mut state.file_query)
                    .desired_width(134.0)
                    .hint_text("Find largest files"),
            );
            if let Some(ext) = state.active_ext_filter.as_ref() {
                if ui
                    .button(format!("{} ×", super::display_ext(ext)))
                    .clicked()
                {
                    state.clear_extension_filter();
                }
            }
        }
        if !state.recycled_paths.is_empty() {
            ui.small("Rescan for updated sizes");
        }
    });
    ui.add_space(4.0);
}

#[expect(
    clippy::too_many_arguments,
    reason = "UI sidebar renderer receives explicit state slices without wrapper churn"
)]
fn sidebar(
    ui: &mut Ui,
    height: f32,
    items: &[Item<'_>],
    map: bool,
    largest: bool,
    selected: Option<&Path>,
    ready: bool,
    action: &mut Option<Action>,
) {
    ScrollArea::vertical()
        .id_salt(("analyze_summary", map, largest))
        .max_height(height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let total = total_bytes(items);
            Frame::none()
                .fill(theme::SURFACE_ALT)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .rounding(9.0)
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.small(if largest {
                        "Matching files · up to 300"
                    } else {
                        "Scanned size"
                    });
                    ui.label(RichText::new(format_bytes(total)).size(25.0).strong());
                    ui.weak(format!("{} items", format_count(items.len() as u64)));
                });
            ui.add_space(4.0);
            if map {
                for item in items.iter().take(MAP_ITEMS) {
                    let response = item_row(ui, *item, total, selected, true, None);
                    handle_item(ui, response, *item, ready, action);
                }
                if let Some(remainder) = items.get(MAP_ITEMS..).filter(|more| !more.is_empty()) {
                    if ui
                        .button(format!("{} smaller items", remainder.len()))
                        .on_hover_text(format_bytes(total_bytes(remainder)))
                        .clicked()
                    {
                        *action = Some(Action::SmallerItems);
                    }
                }
            } else {
                breakdown(ui, items);
            }
        });
}

fn total_bytes(items: &[Item<'_>]) -> u64 {
    items
        .iter()
        .fold(0, |total, item| total.saturating_add(item.bytes))
}

fn breakdown(ui: &mut Ui, items: &[Item<'_>]) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    let mut kind = [0u64; 2];
    let mut age = [0u64; 4];
    let mut size = [0u64; 3];
    for item in items {
        let kind_index = usize::from(!item.folder);
        kind[kind_index] = kind[kind_index].saturating_add(item.bytes);
        let age_index = if item.modified == 0 {
            3
        } else {
            match now.saturating_sub(item.modified) / 86400 {
                0..=30 => 0,
                31..=365 => 1,
                _ => 2,
            }
        };
        age[age_index] = age[age_index].saturating_add(item.bytes);
        let size_index = match item.bytes {
            0..104_857_600 => 2,
            104_857_600..1_073_741_824 => 1,
            _ => 0,
        };
        size[size_index] = size[size_index].saturating_add(item.bytes);
    }
    for (title, labels, values) in [
        ("Kind", &["Folders", "Files"][..], &kind[..]),
        (
            "Latest change",
            &["Last 30 days", "31–365 days", "Over a year", "Unknown"][..],
            &age[..],
        ),
        (
            "Size",
            &["1 GB or more", "100 MB to 1 GB", "Under 100 MB"][..],
            &size[..],
        ),
    ] {
        ui.add_space(6.0);
        ui.strong(title);
        for (label, bytes) in labels.iter().zip(values) {
            ui.horizontal(|ui| {
                ui.small(*label);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.small(format_bytes(*bytes));
                });
            });
        }
    }
}

fn drive_map(
    ui: &mut Ui,
    height: f32,
    items: &[Item<'_>],
    selected: Option<&Path>,
    ready: bool,
    action: &mut Option<Action>,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    ui.painter().rect_filled(rect, 10.0, theme::BG_DARK);
    ui.painter()
        .rect_stroke(rect, 10.0, Stroke::new(1.0_f32, theme::BORDER_SUBTLE));
    let mut map_items: Vec<_> = items
        .iter()
        .take(MAP_ITEMS)
        .map(|item| TreemapItem {
            name: item.name.to_owned(),
            path: item.path.to_path_buf(),
            size_bytes: item.bytes,
            file_count: 0,
            is_dir: item.folder,
            category: item.category,
            ext: String::new(),
            is_extension_bucket: false,
        })
        .collect();
    if let Some(rest) = items.get(MAP_ITEMS..).filter(|more| !more.is_empty()) {
        map_items.push(TreemapItem {
            name: format!("{} smaller items", rest.len()),
            path: PathBuf::new(),
            size_bytes: total_bytes(rest),
            file_count: 0,
            is_dir: false,
            category: FileCategory::Other,
            ext: String::new(),
            is_extension_bucket: false,
        });
    }
    let blocks = compute_squarified_treemap_cached(ui, "overview_drive_map", &map_items, rect.shrink(2.0));
    if blocks.is_empty() {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            "No sized items to map",
            FontId::proportional(13.0),
            theme::TEXT_MUTED,
        );
    }
    for block in blocks.iter() {
        let group = block.item.path.as_os_str().is_empty();
        let item = Item {
            name: &block.item.name,
            path: &block.item.path,
            bytes: block.item.size_bytes,
            modified: 0,
            folder: block.item.is_dir,
            category: block.item.category,
        };
        let tile = block
            .rect
            .shrink(1.5_f32.min(block.rect.width().min(block.rect.height()) * 0.2));
        let response = ui.interact(
            tile,
            ui.make_persistent_id(("overview_tile", item.path)),
            Sense::click(),
        );
        let active = selected == Some(item.path);
        let accent = if group {
            theme::TEXT_SECONDARY
        } else {
            item.accent()
        };
        let tint = |amount| theme::SURFACE_ALT.lerp_to_gamma(accent, amount);
        let painter = ui.painter_at(tile);
        painter.rect_filled(
            tile,
            8.0,
            tint(if response.hovered() || active {
                0.42
            } else if item.folder {
                0.26
            } else {
                0.30
            }),
        );
        painter.rect_stroke(
            tile,
            8.0,
            Stroke::new(
                1.0_f32,
                if active || response.has_focus() {
                    accent
                } else {
                    tint(0.39)
                },
            ),
        );
        if tile.width() >= 42.0 && tile.height() >= 26.0 {
            let center = tile.center();
            let show_size = tile.height() >= 49.0;
            let icon = tile.width() >= 72.0 && tile.height() >= 78.0;
            if icon {
                draw_icon(
                    &painter,
                    center - vec2(0.0, 25.0),
                    item.folder || group,
                    accent,
                );
            }
            let y = center.y - if show_size { 4.0 } else { 0.0 };
            paint_label(
                ui,
                &painter,
                item.name,
                pos2(center.x, y),
                Align2::CENTER_CENTER,
                tile.width() - 12.0,
                13.0,
                theme::TEXT_PRIMARY,
            );
            if show_size {
                paint_label(
                    ui,
                    &painter,
                    &format_bytes(item.bytes),
                    pos2(center.x, y + 17.0),
                    Align2::CENTER_CENTER,
                    tile.width() - 12.0,
                    11.0,
                    theme::TEXT_PRIMARY,
                );
            }
        }
        if group {
            response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, item.name));
            if response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!("{} · {}", item.name, format_bytes(item.bytes)))
                .clicked()
            {
                *action = Some(Action::SmallerItems);
            }
        } else {
            handle_item(ui, response, item, ready, action);
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "UI folder list renderer receives explicit scope and selection parameters"
)]
fn folder_list(
    ui: &mut Ui,
    height: f32,
    items: &[Item<'_>],
    selected: Option<&Path>,
    ready: bool,
    mut tools: Option<&mut AnalyzeTools>,
    scope: (&Path, &str),
    action: &mut Option<Action>,
) {
    ui.strong(scope.1);
    if items.is_empty() {
        ui.weak("No matching items");
        return;
    }
    let max_bytes = items[0].bytes;
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 19.0), Sense::hover());
    let painter = ui.painter_at(head);
    let right = head.right() - ui.spacing().scroll.allocated_width() - 22.0;
    let checkbox_width = if tools.is_some() { 26.0 } else { 0.0 };
    let y = head.center().y;
    let font = FontId::proportional(10.5);
    painter.text(
        pos2(head.left() + checkbox_width + 27.0, y),
        Align2::LEFT_CENTER,
        "Name",
        font.clone(),
        theme::TEXT_SECONDARY,
    );
    if right + 22.0 - head.left() - checkbox_width >= 324.0 {
        painter.text(
            pos2(right - 79.0, y),
            Align2::RIGHT_CENTER,
            "Latest change",
            font.clone(),
            theme::TEXT_SECONDARY,
        );
    }
    painter.text(
        pos2(right, y),
        Align2::RIGHT_CENTER,
        "Size",
        font,
        theme::TEXT_SECONDARY,
    );
    ScrollArea::vertical()
        .id_salt(("analyze_folder_list", scope, items.len()))
        .max_height((height - 45.0).max(0.0))
        .auto_shrink([false, false])
        .show_rows(ui, ROW_HEIGHT, items.len(), |ui, range| {
            for item in &items[range] {
                let response = item_row(
                    ui,
                    *item,
                    max_bytes,
                    selected,
                    false,
                    tools.as_deref_mut().map(|tools| (tools, ready)),
                );
                handle_item(ui, response, *item, ready, action);
            }
        });
}

fn item_row(
    ui: &mut Ui,
    item: Item<'_>,
    scale: u64,
    selected: Option<&Path>,
    compact: bool,
    tools: Option<(&mut AnalyzeTools, bool)>,
) -> Response {
    let (_, mut rect) = ui.allocate_space(vec2(ui.available_width(), ROW_HEIGHT));
    let painter = ui.painter_at(rect);
    if let Some((tools, ready)) = tools {
        let checkbox =
            Rect::from_center_size(pos2(rect.left() + 12.0, rect.center().y), vec2(24.0, 24.0));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("check", item.path))
                .max_rect(checkbox)
                .layout(Layout::left_to_right(Align::Center)),
        );
        tools.checkbox(&mut child, item.path, is_safe_to_recycle(item.path), ready);
        rect.min.x += 26.0;
    }
    let response = ui.interact(
        rect,
        ui.make_persistent_id(("analyze_row", compact, item.path)),
        Sense::click(),
    );
    let accent = item.accent();
    let focused = selected == Some(item.path) || response.has_focus();
    if focused || response.hovered() {
        painter.rect_filled(
            rect,
            5.0,
            if focused {
                theme::CLEANER_SOFT_BG
            } else {
                theme::CARD_BG_HOVER
            },
        );
    } else if !compact {
        painter.rect_filled(rect, 5.0, theme::SURFACE_ALT);
    }
    let y = rect.center().y;
    draw_icon(&painter, pos2(rect.left() + 13.0, y), item.folder, accent);
    let label_x = rect.left() + 27.0;
    let name_end = if compact {
        rect.right() - 16.0
    } else {
        let date_width = if rect.width() >= 324.0 { 105.0 } else { 0.0 };
        let bytes_right = rect.right() - 22.0;
        let bar_right = bytes_right - 79.0 - date_width;
        let usable = (bar_right - label_x - 7.0).max(0.0);
        if usable > 0.0 && scale > 0 && item.bytes > 0 {
            let width = (usable * (item.bytes as f64 / scale as f64).min(1.0) as f32).max(1.0);
            painter.rect_filled(
                Rect::from_min_size(
                    pos2(label_x, rect.top() + 4.0),
                    vec2(width, rect.height() - 8.0),
                ),
                4.0,
                accent.gamma_multiply(0.10),
            );
            painter.rect_filled(
                Rect::from_min_size(pos2(label_x, rect.bottom() - 5.0), vec2(width, 2.0)),
                1.0,
                accent.gamma_multiply(0.82),
            );
        }
        paint_label(
            ui,
            &painter,
            &format_bytes(item.bytes),
            pos2(bytes_right, y),
            Align2::RIGHT_CENTER,
            71.0,
            12.0,
            theme::TEXT_PRIMARY,
        );
        if date_width > 0.0 {
            let date = modified_label(item.modified);
            paint_label(
                ui,
                &painter,
                &date,
                pos2(bytes_right - 79.0, y),
                Align2::RIGHT_CENTER,
                date_width - 7.0,
                11.0,
                theme::TEXT_SECONDARY,
            );
        }
        bar_right - 7.0
    };
    let subtitle = if compact {
        let fraction = if scale == 0 {
            0.0
        } else {
            item.bytes as f64 / scale as f64 * 100.0
        };
        if fraction > 0.0 && fraction < 1.0 {
            format!("{} · <1%", format_bytes(item.bytes))
        } else {
            format!("{} · {fraction:.0}%", format_bytes(item.bytes))
        }
    } else if item.folder {
        "Folder".into()
    } else {
        item.category.to_string()
    };
    paint_label(
        ui,
        &painter,
        item.name,
        pos2(label_x, y - 7.0),
        Align2::LEFT_CENTER,
        name_end - label_x,
        12.5,
        theme::TEXT_PRIMARY,
    );
    paint_label(
        ui,
        &painter,
        &subtitle,
        pos2(label_x, y + 8.0),
        Align2::LEFT_CENTER,
        name_end - label_x,
        10.5,
        theme::TEXT_SECONDARY,
    );
    if item.folder {
        painter.text(
            pos2(rect.right() - 7.0, y),
            Align2::RIGHT_CENTER,
            "›",
            FontId::proportional(16.0),
            theme::TEXT_SECONDARY,
        );
    }
    response
}

fn handle_item(
    ui: &Ui,
    response: Response,
    item: Item<'_>,
    ready: bool,
    action: &mut Option<Action>,
) {
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, item.name));
    if response.clicked() {
        *action = Some(item.activate());
    }
    let menu = response.context_menu(|ui| {
        let chosen = if item.folder && ui.button("Browse folder").clicked() {
            Some(item.activate())
        } else if ui.button("Open in Explorer").clicked() {
            Some(Action::Explorer(item.path.to_owned()))
        } else if ui.button("Copy path").clicked() {
            Some(Action::Copy(item.path.to_owned()))
        } else if ui
            .add_enabled(
                ready && is_safe_to_recycle(item.path),
                egui::Button::new("Move to Recycle Bin"),
            )
            .clicked()
        {
            Some(Action::Recycle(item.path.to_owned()))
        } else {
            None
        };
        if chosen.is_some() {
            *action = chosen;
            ui.close_menu();
        }
    });
    if menu.is_none() {
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_ui(|ui| {
                ui.label(format!(
                    "{}\n{} · {}",
                    item.path.display(),
                    format_bytes(item.bytes),
                    if item.folder {
                        "Click to browse"
                    } else {
                        "Click to inspect"
                    }
                ));
            });
    } else {
        ui.ctx().set_cursor_icon(CursorIcon::Default);
    }
}

fn draw_icon(painter: &egui::Painter, center: Pos2, folder: bool, color: Color32) {
    if folder {
        theme::draw_folder_icon(painter, center, 15.0, color);
    } else {
        theme::draw_file_icon(painter, center, 14.0, color);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "painter text helper takes explicit position, alignment, width, size, and color"
)]
fn paint_label(
    ui: &Ui,
    painter: &egui::Painter,
    text: &str,
    pos: Pos2,
    align: Align2,
    width: f32,
    size: f32,
    color: Color32,
) {
    if width <= 0.0 {
        return;
    }
    let galley = egui::WidgetText::from(RichText::new(text).font(FontId::proportional(size)))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            width,
            egui::TextStyle::Body,
        );
    let rect = align.anchor_size(pos, galley.size());
    painter.galley(rect.min, galley, color);
}

fn modified_label(timestamp: u64) -> String {
    if timestamp == 0 {
        return "—".into();
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        if let Some(ticks) = timestamp
            .checked_add(11_644_473_600)
            .and_then(|s| s.checked_mul(10_000_000))
        {
            let file_time = FILETIME {
                dwLowDateTime: ticks as u32,
                dwHighDateTime: (ticks >> 32) as u32,
            };
            let mut utc = SYSTEMTIME::default();
            let mut local = SYSTEMTIME::default();
            // SAFETY: Both `file_time` and `utc`/`local` are valid stack-allocated Win32 structs.
            let ok_utc = unsafe { FileTimeToSystemTime(&file_time, &mut utc) }.is_ok();
            // SAFETY: `utc` was initialized by `FileTimeToSystemTime` and `local` is a valid stack out-param.
            if ok_utc
                && unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.is_ok()
            {
                return format!("{:04}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay);
            }
        }
    }
    "—".into()
}
