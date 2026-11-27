use std::f32::consts::{PI, TAU};

use egui::{
    Align2, Color32, Context, CursorIcon, FontId, IconData, Margin, Painter, Pos2, Rect, Response,
    Rounding, Sense, Shape, Stroke, Ui, Vec2, Visuals,
};

use crate::types::ControlMethod;

// ---------------------------------------------------------------------------
// Color Palette — Windows 11-Inspired Dark Slate + Amber / Cyan / Emerald
// ---------------------------------------------------------------------------

pub const BG_DARK: Color32 = Color32::from_rgb(0x12, 0x14, 0x18);
pub const SURFACE_ALT: Color32 = Color32::from_rgb(0x16, 0x1A, 0x20);
pub const CARD_BG: Color32 = Color32::from_rgb(0x1B, 0x1F, 0x26);
pub const CARD_BG_HOVER: Color32 = Color32::from_rgb(0x21, 0x26, 0x30);
pub const CONTROL_BG: Color32 = Color32::from_rgb(0x24, 0x2A, 0x35);
pub const CONTROL_BG_HOVER: Color32 = Color32::from_rgb(0x2D, 0x34, 0x42);
pub const TRACK_BG: Color32 = Color32::from_rgb(0x28, 0x2F, 0x3B);

pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x30, 0x3C);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x21, 0x26, 0x30);

// Warm Amber/Gold — Brightness accent
pub const ACCENT: Color32 = Color32::from_rgb(0xF5, 0xA6, 0x23);
pub const ACCENT_LIGHT: Color32 = Color32::from_rgb(0xFF, 0xB8, 0x4D);
pub const ACCENT_SOFT_BG: Color32 = Color32::from_rgb(0x34, 0x24, 0x0B);
pub const ACCENT_BORDER: Color32 = Color32::from_rgb(0xB8, 0x7D, 0x1C);

// Cool Sky/Cyan — Volume accent
pub const AUDIO_ACCENT: Color32 = Color32::from_rgb(0x38, 0xBD, 0xF8);
pub const AUDIO_ACCENT_LIGHT: Color32 = Color32::from_rgb(0x7D, 0xD3, 0xFC);
pub const AUDIO_SOFT_BG: Color32 = Color32::from_rgb(0x11, 0x26, 0x36);
pub const AUDIO_BORDER: Color32 = Color32::from_rgb(0x1E, 0x5A, 0x7A);

// Emerald/Mint — Disk & Cleaner accent
pub const CLEANER_ACCENT: Color32 = Color32::from_rgb(0x10, 0xB9, 0x81);
pub const CLEANER_ACCENT_LIGHT: Color32 = Color32::from_rgb(0x34, 0xD3, 0x99);
pub const CLEANER_SOFT_BG: Color32 = Color32::from_rgb(0x11, 0x2B, 0x22);
pub const CLEANER_BORDER: Color32 = Color32::from_rgb(0x1E, 0x6B, 0x52);

// Muted / Danger / High Usage tint
pub const MUTED_BG: Color32 = Color32::from_rgb(0x2B, 0x1A, 0x1E);
pub const MUTED_BORDER: Color32 = Color32::from_rgb(0x6E, 0x33, 0x3B);
pub const MUTED_FG: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF0, 0xF2, 0xF6);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x9C, 0xA3, 0xAF);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x6B, 0x72, 0x80);

pub const STATUS_OK: Color32 = Color32::from_rgb(0x34, 0xD3, 0x99);
pub const STATUS_ERR: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);

pub const CARD_ROUNDING: f32 = 12.0;
pub const CONTROL_ROUNDING: f32 = 8.0;

// ---------------------------------------------------------------------------
// Global Theme Configuration
// ---------------------------------------------------------------------------

pub fn apply_theme(ctx: &Context) {
    let mut style = (*ctx.style()).clone();

    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.window_margin = Margin::same(0.0);
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.floating = true;

    let mut visuals = Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = BG_DARK;
    visuals.window_fill = BG_DARK;
    visuals.extreme_bg_color = SURFACE_ALT;
    visuals.faint_bg_color = CARD_BG;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.window_rounding = Rounding::same(CARD_ROUNDING);
    visuals.menu_rounding = Rounding::same(CONTROL_ROUNDING);
    visuals.selection.bg_fill = ACCENT_SOFT_BG;
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);

    visuals.widgets.noninteractive.bg_fill = CARD_BG;
    visuals.widgets.noninteractive.weak_bg_fill = CARD_BG;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.noninteractive.rounding = Rounding::same(CONTROL_ROUNDING);

    visuals.widgets.inactive.bg_fill = CONTROL_BG;
    visuals.widgets.inactive.weak_bg_fill = CONTROL_BG;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.inactive.rounding = Rounding::same(CONTROL_ROUNDING);

    visuals.widgets.hovered.bg_fill = CONTROL_BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = CONTROL_BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BORDER);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    visuals.widgets.hovered.rounding = Rounding::same(CONTROL_ROUNDING);

    visuals.widgets.active.bg_fill = ACCENT_SOFT_BG;
    visuals.widgets.active.weak_bg_fill = ACCENT_SOFT_BG;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, ACCENT_LIGHT);
    visuals.widgets.active.rounding = Rounding::same(CONTROL_ROUNDING);

    style.visuals = visuals;
    ctx.set_style(style);
}

// ---------------------------------------------------------------------------
// Badge & Usage Bar Helpers
// ---------------------------------------------------------------------------

pub fn method_badge_colors(method: ControlMethod) -> (Color32, Color32, Color32) {
    match method {
        ControlMethod::Wmi => (
            Color32::from_rgb(0x16, 0x2A, 0x38),
            Color32::from_rgb(0x26, 0x52, 0x6E),
            Color32::from_rgb(0x56, 0xCC, 0xF2),
        ),
        ControlMethod::DdcCi => (
            Color32::from_rgb(0x15, 0x2D, 0x26),
            Color32::from_rgb(0x23, 0x57, 0x47),
            Color32::from_rgb(0x4A, 0xDE, 0x80),
        ),
        ControlMethod::SoftwareGamma => (
            Color32::from_rgb(0x26, 0x1F, 0x38),
            Color32::from_rgb(0x4A, 0x3A, 0x70),
            Color32::from_rgb(0xB7, 0x9C, 0xFA),
        ),
    }
}

/// Color-codes a drive usage percentage: emerald (<70%), amber (70..=85%), coral (>85%).
pub fn drive_usage_color(used_percent: f32) -> Color32 {
    if used_percent > 85.0 {
        MUTED_FG
    } else if used_percent >= 70.0 {
        ACCENT
    } else {
        CLEANER_ACCENT_LIGHT
    }
}

pub fn draw_pill_badge(ui: &mut Ui, text: &str, bg: Color32, border: Color32, text_color: Color32) {
    let font = FontId::proportional(10.0);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, text_color);
    let padding = Vec2::new(6.5, 2.0);
    let desired_size = galley.size() + padding * 2.0;
    let (rect, _) = ui.allocate_exact_size(desired_size, Sense::hover());

    if ui.is_rect_visible(rect) {
        let rounding = Rounding::same(rect.height() * 0.5);
        ui.painter().rect_filled(rect, rounding, bg);
        ui.painter()
            .rect_stroke(rect, rounding, Stroke::new(1.0_f32, border));
        let text_pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, text_color);
    }
}

pub fn draw_usage_bar(painter: &Painter, rect: Rect, fraction: f32, fill_color: Color32) {
    let f = fraction.clamp(0.0, 1.0);
    let rounding = Rounding::same(rect.height() * 0.5);
    painter.rect_filled(rect, rounding, TRACK_BG);
    if f > 0.002 {
        let fill_w = (rect.width() * f).max(rect.height().min(rect.width()));
        let fill_rect = Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
        painter.rect_filled(fill_rect, rounding, fill_color);
    }
}

// ---------------------------------------------------------------------------
// Vector Icons Painted Directly via egui::Painter (No Emoji Dependencies)
// ---------------------------------------------------------------------------

/// Draws a crisp sun icon whose warm glow scales gently with `brightness_norm` (0.0..=1.0).
pub fn draw_sun_icon(painter: &Painter, center: Pos2, radius: f32, brightness_norm: f32) {
    let b = brightness_norm.clamp(0.0, 1.0);

    let halo_alpha = (18.0 + b * 36.0) as u8;
    painter.circle_filled(
        center,
        radius * (1.15 + b * 0.2),
        Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), halo_alpha),
    );

    let core_radius = radius * 0.44;
    let core_color = lerp_color(ACCENT, ACCENT_LIGHT, b * 0.65);
    painter.circle_filled(center, core_radius, core_color);

    painter.circle_filled(
        center + Vec2::new(-core_radius * 0.18, -core_radius * 0.18),
        core_radius * 0.35,
        Color32::from_rgba_unmultiplied(255, 240, 200, (90.0 + b * 90.0) as u8),
    );

    let ray_inner = radius * 0.64;
    let ray_outer = radius * (0.90 + b * 0.12);
    let ray_stroke = Stroke::new((radius * 0.14).clamp(1.4, 2.4), core_color);
    for i in 0..8 {
        let angle = (i as f32) * (TAU / 8.0);
        let dir = Vec2::new(angle.cos(), angle.sin());
        painter.line_segment(
            [center + dir * ray_inner, center + dir * ray_outer],
            ray_stroke,
        );
    }
}

/// Draws a crisp dynamic speaker icon that reflects muted state (diagonal slash)
/// or low / medium / high sound waves without relying on system emoji fonts.
pub fn draw_speaker_icon(
    painter: &Painter,
    center: Pos2,
    size: f32,
    volume: u8,
    muted: bool,
    color: Color32,
) {
    let s = size * 0.5;
    let body_color = if muted { TEXT_MUTED } else { color };

    let left_x = center.x - s * 0.72;
    let neck_x = center.x - s * 0.34;
    let cone_x = center.x + s * 0.04;
    let body_half_h = s * 0.28;
    let cone_half_h = s * 0.62;

    let body_rect = Rect::from_min_max(
        Pos2::new(left_x, center.y - body_half_h),
        Pos2::new(neck_x + 0.5, center.y + body_half_h),
    );
    painter.rect_filled(body_rect, Rounding::same(1.5), body_color);

    let cone_points = vec![
        Pos2::new(neck_x, center.y - body_half_h),
        Pos2::new(cone_x, center.y - cone_half_h),
        Pos2::new(cone_x, center.y + cone_half_h),
        Pos2::new(neck_x, center.y + body_half_h),
    ];
    painter.add(Shape::convex_polygon(cone_points, body_color, Stroke::NONE));

    if muted {
        let slash_from = Pos2::new(center.x - s * 0.68, center.y - s * 0.68);
        let slash_to = Pos2::new(center.x + s * 0.72, center.y + s * 0.72);
        painter.line_segment([slash_from, slash_to], Stroke::new(3.4_f32, MUTED_BG));
        painter.line_segment([slash_from, slash_to], Stroke::new(1.9_f32, MUTED_FG));
        return;
    }

    let waves = if volume == 0 {
        0
    } else if volume <= 33 {
        1
    } else if volume <= 66 {
        2
    } else {
        3
    };

    let arc_origin = Pos2::new(cone_x - s * 0.04, center.y);
    let wave_stroke = Stroke::new((size * 0.085).clamp(1.3, 1.8), color);

    for w in 0..waves {
        let r = s * (0.34 + w as f32 * 0.24);
        let max_angle = 0.62 + w as f32 * 0.08;
        let steps = 8;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let a = -max_angle + 2.0 * max_angle * t;
            pts.push(arc_origin + Vec2::new(a.cos(), a.sin()) * r);
        }
        painter.add(Shape::line(pts, wave_stroke));
    }
}

/// Draws a clean circular refresh arrow icon.
pub fn draw_refresh_icon(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    color: Color32,
    angle_offset: f32,
) {
    let segments = 16;
    let start_angle = -PI * 0.35 + angle_offset;
    let sweep = TAU * 0.76;
    let stroke = Stroke::new(1.75_f32, color);

    let mut points = Vec::with_capacity(segments + 1);
    for i in 0..=segments {
        let t = i as f32 / segments as f32;
        let a = start_angle + sweep * t;
        points.push(center + Vec2::new(a.cos(), a.sin()) * radius);
    }
    painter.add(Shape::line(points, stroke));

    let end_angle = start_angle + sweep;
    let tip = center + Vec2::new(end_angle.cos(), end_angle.sin()) * radius;
    let tangent = Vec2::new(-end_angle.sin(), end_angle.cos());
    let radial = Vec2::new(end_angle.cos(), end_angle.sin());
    let head_len = radius * 0.48;

    let wing1 = tip - tangent * head_len + radial * (head_len * 0.55);
    let wing2 = tip - tangent * (head_len * 0.45) - radial * (head_len * 0.72);
    painter.line_segment([tip, wing1], stroke);
    painter.line_segment([tip, wing2], stroke);
}

/// Draws a minimalist monitor glyph for the empty state.
pub fn draw_monitor_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let screen_w = size;
    let screen_h = size * 0.66;
    let screen_center = center + Vec2::new(0.0, -size * 0.12);
    let screen_rect = Rect::from_center_size(screen_center, Vec2::new(screen_w, screen_h));
    let stroke = Stroke::new(1.8_f32, color);

    painter.rect_stroke(screen_rect, Rounding::same(size * 0.12), stroke);

    let neck_top = Pos2::new(center.x, screen_rect.bottom());
    let neck_bottom = Pos2::new(center.x, screen_rect.bottom() + size * 0.18);
    painter.line_segment([neck_top, neck_bottom], stroke);

    let base_half = size * 0.24;
    painter.line_segment(
        [
            Pos2::new(center.x - base_half, neck_bottom.y),
            Pos2::new(center.x + base_half, neck_bottom.y),
        ],
        stroke,
    );
}

/// Draws a crisp SSD / hard drive icon with a small LED dot.
pub fn draw_drive_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let w = size * 0.92;
    let h = size * 0.62;
    let body = Rect::from_center_size(center, Vec2::new(w, h));
    let stroke = Stroke::new(1.5_f32, color);

    painter.rect_stroke(body, Rounding::same(3.0), stroke);
    // Horizontal bay slot line
    let split_y = body.bottom() - h * 0.34;
    painter.line_segment(
        [
            Pos2::new(body.left() + 1.0, split_y),
            Pos2::new(body.right() - 1.0, split_y),
        ],
        Stroke::new(1.2_f32, color),
    );
    // Activity LED dot
    painter.circle_filled(
        Pos2::new(body.right() - w * 0.2, body.bottom() - h * 0.17),
        1.4,
        color,
    );
}

/// Draws a clean folder icon (filled tint + crisp outline).
pub fn draw_folder_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let w = size * 0.92;
    let h = size * 0.72;
    let left = center.x - w * 0.5;
    let top = center.y - h * 0.5;

    let tab = Rect::from_min_size(Pos2::new(left, top), Vec2::new(w * 0.44, h * 0.24));
    let body = Rect::from_min_size(
        Pos2::new(left, top + h * 0.18),
        Vec2::new(w, h * 0.82),
    );
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 44);
    let stroke = Stroke::new(1.4_f32, color);

    painter.rect_filled(tab, Rounding::same(2.0), fill);
    painter.rect_filled(body, Rounding::same(2.5), fill);
    painter.rect_stroke(body, Rounding::same(2.5), stroke);
    painter.line_segment(
        [
            Pos2::new(tab.left() + 1.0, tab.top()),
            Pos2::new(tab.right(), tab.top()),
        ],
        stroke,
    );
}

/// Draws a clean document/file icon with folded top-right corner.
pub fn draw_file_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let w = size * 0.68;
    let h = size * 0.84;
    let rect = Rect::from_center_size(center, Vec2::new(w, h));
    let fold = w * 0.32;
    let stroke = Stroke::new(1.35_f32, color);

    let outline = vec![
        Pos2::new(rect.left(), rect.top()),
        Pos2::new(rect.right() - fold, rect.top()),
        Pos2::new(rect.right(), rect.top() + fold),
        Pos2::new(rect.right(), rect.bottom()),
        Pos2::new(rect.left(), rect.bottom()),
        Pos2::new(rect.left(), rect.top()),
    ];
    painter.add(Shape::line(outline, stroke));
    painter.line_segment(
        [
            Pos2::new(rect.right() - fold, rect.top()),
            Pos2::new(rect.right() - fold, rect.top() + fold),
        ],
        stroke,
    );
    painter.line_segment(
        [
            Pos2::new(rect.right() - fold, rect.top() + fold),
            Pos2::new(rect.right(), rect.top() + fold),
        ],
        stroke,
    );
}

/// Draws a crisp 2-line sliders icon for the Controls tab.
pub fn draw_sliders_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let half = size * 0.42;
    let y1 = center.y - size * 0.18;
    let y2 = center.y + size * 0.18;
    let stroke = Stroke::new(1.5_f32, color);

    painter.line_segment(
        [Pos2::new(center.x - half, y1), Pos2::new(center.x + half, y1)],
        stroke,
    );
    painter.line_segment(
        [Pos2::new(center.x - half, y2), Pos2::new(center.x + half, y2)],
        stroke,
    );
    painter.circle_filled(Pos2::new(center.x - half * 0.25, y1), 2.3, color);
    painter.circle_filled(Pos2::new(center.x + half * 0.35, y2), 2.3, color);
}

/// Draws a crisp shield emblem for Admin / MFT Turbo elevation badges.
pub fn draw_shield_icon(painter: &Painter, center: Pos2, size: f32, color: Color32) {
    let hw = size * 0.38;
    let hh = size * 0.46;
    let pts = vec![
        Pos2::new(center.x, center.y - hh),
        Pos2::new(center.x + hw, center.y - hh * 0.55),
        Pos2::new(center.x + hw * 0.85, center.y + hh * 0.22),
        Pos2::new(center.x, center.y + hh),
        Pos2::new(center.x - hw * 0.85, center.y + hh * 0.22),
        Pos2::new(center.x - hw, center.y - hh * 0.55),
    ];
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40);
    painter.add(Shape::convex_polygon(pts, fill, Stroke::new(1.35_f32, color)));
}

/// Draws a crisp custom checkbox with emerald checkmark.
pub fn custom_checkbox(ui: &mut Ui, checked: &mut bool) -> bool {
    let size = Vec2::new(17.0, 17.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);

    let mut changed = false;
    if response.clicked() {
        *checked = !*checked;
        changed = true;
    }

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let rounding = Rounding::same(4.5);
        let (bg, border) = if *checked {
            (
                if response.hovered() {
                    CLEANER_ACCENT_LIGHT
                } else {
                    CLEANER_ACCENT
                },
                CLEANER_ACCENT_LIGHT,
            )
        } else if response.hovered() {
            (CONTROL_BG_HOVER, CLEANER_BORDER)
        } else {
            (CONTROL_BG, BORDER)
        };

        painter.rect_filled(rect, rounding, bg);
        painter.rect_stroke(rect, rounding, Stroke::new(1.0_f32, border));

        if *checked {
            let p1 = Pos2::new(rect.left() + 4.0, rect.center().y + 0.5);
            let p2 = Pos2::new(rect.center().x - 1.0, rect.bottom() - 4.0);
            let p3 = Pos2::new(rect.right() - 3.5, rect.top() + 4.5);
            let check_stroke = Stroke::new(2.0_f32, BG_DARK);
            painter.line_segment([p1, p2], check_stroke);
            painter.line_segment([p2, p3], check_stroke);
        }
    }

    changed
}

// ---------------------------------------------------------------------------
// Custom Interactive Widgets
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SliderTone {
    Amber,
    Cyan,
    Muted,
}

#[derive(Clone, Copy, Default)]
pub struct SliderOutcome {
    pub changed: bool,
    pub dragging: bool,
}

/// Custom wide, smooth Windows 11-style slider shared by brightness and volume cards.
pub fn styled_slider(
    ui: &mut Ui,
    value: &mut u8,
    min: u8,
    max: u8,
    tone: SliderTone,
) -> SliderOutcome {
    let min_val = min.min(max);
    let max_val = max.max(min_val);
    let span = (max_val - min_val).max(1) as f32;

    let desired_width = ui.available_width().max(80.0);
    let desired_height = 26.0;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(desired_width, desired_height), Sense::click_and_drag());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);

    let thumb_radius_base = 8.0;
    let track_left = rect.left() + thumb_radius_base + 2.0;
    let track_right = rect.right() - thumb_radius_base - 2.0;
    let track_width = (track_right - track_left).max(1.0);
    let center_y = rect.center().y;

    let mut changed = false;
    let dragging = response.dragged() || response.is_pointer_button_down_on();

    if (response.dragged() || response.clicked()) && response.interact_pointer_pos().is_some() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let t = ((pointer.x - track_left) / track_width).clamp(0.0, 1.0);
            let new_val = (min_val as f32 + t * (max_val - min_val) as f32).round() as u8;
            let clamped = new_val.clamp(min_val, max_val);
            if clamped != *value {
                *value = clamped;
                changed = true;
            }
        }
    }

    if response.hovered() {
        let scroll_delta = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll_delta.abs() >= 15.0 {
            let step: i16 = if scroll_delta > 0.0 { 2 } else { -2 };
            let next = ((*value as i16) + step).clamp(min_val as i16, max_val as i16) as u8;
            if next != *value {
                *value = next;
                changed = true;
            }
        }
    }

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let t = ((*value).saturating_sub(min_val) as f32 / span).clamp(0.0, 1.0);
        let thumb_x = track_left + t * track_width;

        let track_height = 6.5;
        let track_rect = Rect::from_min_max(
            Pos2::new(track_left, center_y - track_height * 0.5),
            Pos2::new(track_right, center_y + track_height * 0.5),
        );
        let track_rounding = Rounding::same(track_height * 0.5);

        painter.rect_filled(track_rect, track_rounding, TRACK_BG);

        let fill_color = match tone {
            SliderTone::Amber => lerp_color(ACCENT, ACCENT_LIGHT, t * 0.45),
            SliderTone::Cyan => lerp_color(AUDIO_ACCENT, AUDIO_ACCENT_LIGHT, t * 0.45),
            SliderTone::Muted => Color32::from_rgb(0x52, 0x5E, 0x70),
        };
        if thumb_x > track_left + 1.0 {
            let active_rect = Rect::from_min_max(
                track_rect.min,
                Pos2::new(thumb_x.max(track_left + track_height), track_rect.max.y),
            );
            painter.rect_filled(active_rect, track_rounding, fill_color);
        }

        let hovered = response.hovered();
        let thumb_center = Pos2::new(thumb_x, center_y);

        if dragging || hovered {
            let glow_radius = if dragging { 13.5 } else { 11.5 };
            let glow_alpha = if dragging { 55 } else { 32 };
            painter.circle_filled(
                thumb_center,
                glow_radius,
                Color32::from_rgba_unmultiplied(
                    fill_color.r(),
                    fill_color.g(),
                    fill_color.b(),
                    glow_alpha,
                ),
            );
        }

        let thumb_r = if dragging {
            9.0
        } else if hovered {
            8.5
        } else {
            thumb_radius_base
        };
        let thumb_center_fill = if tone == SliderTone::Muted {
            Color32::from_rgb(0xCB, 0xD5, 0xE1)
        } else {
            Color32::from_rgb(0xF8, 0xFA, 0xFC)
        };
        painter.circle_filled(thumb_center, thumb_r, thumb_center_fill);
        painter.circle_stroke(thumb_center, thumb_r - 1.0, Stroke::new(2.1_f32, fill_color));

        let inner_r = if dragging { 3.0 } else { 2.4 };
        painter.circle_filled(thumb_center, inner_r, fill_color);
    }

    SliderOutcome { changed, dragging }
}

pub fn brightness_slider(
    ui: &mut Ui,
    value: &mut u8,
    min: u8,
    max: u8,
    accent_enabled: bool,
) -> SliderOutcome {
    let tone = if accent_enabled {
        SliderTone::Amber
    } else {
        SliderTone::Muted
    };
    styled_slider(ui, value, min, max, tone)
}

pub fn volume_slider(ui: &mut Ui, value: &mut u8, muted: bool) -> SliderOutcome {
    let tone = if muted {
        SliderTone::Muted
    } else {
        SliderTone::Cyan
    };
    styled_slider(ui, value, 0, 100, tone)
}

/// Windows 11-style pill toggle switch. Returns `true` when toggled.
pub fn toggle_switch(ui: &mut Ui, on: &mut bool) -> bool {
    let desired_size = Vec2::new(38.0, 20.0);
    let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);

    let mut changed = false;
    if response.clicked() {
        *on = !*on;
        changed = true;
    }

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool(response.id, *on);
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let bg = if *on {
            if response.hovered() {
                ACCENT_LIGHT
            } else {
                ACCENT
            }
        } else if response.hovered() {
            CONTROL_BG_HOVER
        } else {
            CONTROL_BG
        };
        let border = if *on { ACCENT_LIGHT } else { BORDER };

        painter.rect_filled(rect, Rounding::same(radius), bg);
        painter.rect_stroke(rect, Rounding::same(radius), Stroke::new(1.0_f32, border));

        let circle_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let knob_color = if *on {
            Color32::from_rgb(0x12, 0x14, 0x18)
        } else {
            TEXT_PRIMARY
        };
        painter.circle_filled(Pos2::new(circle_x, rect.center().y), radius - 3.8, knob_color);
    }

    changed
}

/// Compact `-5` / `+5` step button styled to match card controls.
pub fn step_button(ui: &mut Ui, label: &str, tone: SliderTone) -> Response {
    let desired_size = Vec2::new(34.0, 24.0);
    let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let (active_bg, active_border, active_fg, hover_border) = match tone {
            SliderTone::Cyan => (AUDIO_SOFT_BG, AUDIO_ACCENT, AUDIO_ACCENT_LIGHT, AUDIO_BORDER),
            SliderTone::Amber | SliderTone::Muted => {
                (ACCENT_SOFT_BG, ACCENT, ACCENT_LIGHT, ACCENT_BORDER)
            }
        };

        let (bg, border, fg) = if response.is_pointer_button_down_on() {
            (active_bg, active_border, active_fg)
        } else if response.hovered() {
            (CONTROL_BG_HOVER, hover_border, TEXT_PRIMARY)
        } else {
            (CONTROL_BG, BORDER, TEXT_SECONDARY)
        };

        let rounding = Rounding::same(7.0);
        painter.rect_filled(rect, rounding, bg);
        painter.rect_stroke(rect, rounding, Stroke::new(1.0_f32, border));
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            fg,
        );
    }

    response
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActionStyle {
    Neutral,
    EmeraldSolid,
    EmeraldSubtle,
    DangerSolid,
    AmberSubtle,
}

/// Clean rounded action button with consistent Windows 11 styling.
pub fn action_button(
    ui: &mut Ui,
    label: &str,
    size: Vec2,
    style: ActionStyle,
    enabled: bool,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let response = if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let hovered = enabled && response.hovered();
        let down = enabled && response.is_pointer_button_down_on();

        let (bg, border, fg) = if !enabled {
            (CONTROL_BG, BORDER_SUBTLE, TEXT_MUTED)
        } else {
            match style {
                ActionStyle::Neutral => {
                    if down {
                        (CLEANER_SOFT_BG, CLEANER_ACCENT, CLEANER_ACCENT_LIGHT)
                    } else if hovered {
                        (CONTROL_BG_HOVER, CLEANER_BORDER, TEXT_PRIMARY)
                    } else {
                        (CONTROL_BG, BORDER, TEXT_SECONDARY)
                    }
                }
                ActionStyle::EmeraldSolid => {
                    if down {
                        (CLEANER_ACCENT, CLEANER_ACCENT_LIGHT, BG_DARK)
                    } else if hovered {
                        (CLEANER_ACCENT_LIGHT, CLEANER_ACCENT_LIGHT, BG_DARK)
                    } else {
                        (CLEANER_ACCENT, CLEANER_ACCENT, BG_DARK)
                    }
                }
                ActionStyle::EmeraldSubtle => {
                    if down {
                        (CLEANER_ACCENT, CLEANER_ACCENT_LIGHT, BG_DARK)
                    } else if hovered {
                        (CLEANER_SOFT_BG, CLEANER_ACCENT, CLEANER_ACCENT_LIGHT)
                    } else {
                        (CLEANER_SOFT_BG, CLEANER_BORDER, CLEANER_ACCENT_LIGHT)
                    }
                }
                ActionStyle::DangerSolid => {
                    if down || hovered {
                        (MUTED_FG, MUTED_FG, BG_DARK)
                    } else {
                        (Color32::from_rgb(0xDC, 0x4E, 0x4E), MUTED_FG, TEXT_PRIMARY)
                    }
                }
                ActionStyle::AmberSubtle => {
                    if down || hovered {
                        (ACCENT_SOFT_BG, ACCENT, ACCENT_LIGHT)
                    } else {
                        (ACCENT_SOFT_BG, ACCENT_BORDER, ACCENT_LIGHT)
                    }
                }
            }
        };

        let rounding = Rounding::same(7.0);
        painter.rect_filled(rect, rounding, bg);
        painter.rect_stroke(rect, rounding, Stroke::new(1.0_f32, border));
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(11.5),
            fg,
        );
    }

    response
}

// ---------------------------------------------------------------------------
// Procedural Window Icon (32x32 RGBA Amber Sun on Dark Rounded Slate)
// ---------------------------------------------------------------------------

pub fn build_app_icon() -> IconData {
    let size: u32 = 32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let center = (size as f32 - 1.0) * 0.5;

    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 - center;
            let fy = y as f32 - center;
            let dist = (fx * fx + fy * fy).sqrt();

            let corner_r = 7.0;
            let half = 15.0;
            let qx = (fx.abs() - (half - corner_r)).max(0.0);
            let qy = (fy.abs() - (half - corner_r)).max(0.0);
            let sdf_box = (qx * qx + qy * qy).sqrt() - corner_r;

            let idx = ((y * size + x) * 4) as usize;
            if sdf_box > 0.7 {
                continue;
            }

            let bg_alpha = (1.0 - (sdf_box + 0.3).clamp(0.0, 1.0)).clamp(0.0, 1.0);
            let mut r = BG_DARK.r() as f32;
            let mut g = BG_DARK.g() as f32;
            let mut b = BG_DARK.b() as f32;

            if dist < 13.0 {
                let glow = (1.0 - dist / 13.0).powi(2) * 0.35;
                r = r * (1.0 - glow) + ACCENT.r() as f32 * glow;
                g = g * (1.0 - glow) + ACCENT.g() as f32 * glow;
                b = b * (1.0 - glow) + ACCENT.b() as f32 * glow;
            }

            let core_cov = (5.4 - dist).clamp(0.0, 1.0);

            let angle = fy.atan2(fx);
            let sector = ((angle / (TAU / 8.0)).round()) * (TAU / 8.0);
            let cos_s = sector.cos();
            let sin_s = sector.sin();
            let along = fx * cos_s + fy * sin_s;
            let perp = (-fx * sin_s + fy * cos_s).abs();
            let ray_cov = if (7.2..=11.4).contains(&along) {
                (1.25 - perp).clamp(0.0, 1.0)
            } else {
                0.0
            };

            let sun_cov = core_cov.max(ray_cov);
            if sun_cov > 0.0 {
                r = r * (1.0 - sun_cov) + ACCENT_LIGHT.r() as f32 * sun_cov;
                g = g * (1.0 - sun_cov) + ACCENT_LIGHT.g() as f32 * sun_cov;
                b = b * (1.0 - sun_cov) + ACCENT_LIGHT.b() as f32 * sun_cov;
            }

            rgba[idx] = r.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
            rgba[idx + 3] = (bg_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    IconData {
        rgba,
        width: size,
        height: size,
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    Color32::from_rgb(
        (a.r() as f32 + (b.r() as f32 - a.r() as f32) * t).round() as u8,
        (a.g() as f32 + (b.g() as f32 - a.g() as f32) * t).round() as u8,
        (a.b() as f32 + (b.b() as f32 - a.b() as f32) * t).round() as u8,
    )
}
