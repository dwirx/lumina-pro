use std::time::{Duration, Instant};

use egui::{Align2, Color32, Context, FontFamily, FontId, Pos2, Rect, Sense, Ui, Vec2};

const QUOTE: &str = "I wandered lonely as a cloud";
const DURATION: Duration = Duration::from_secs(90);
const HOLD: Duration = Duration::from_millis(1500);

pub(super) fn install_font(ctx: &Context) {
    let Some(windows) = std::env::var_os("WINDIR") else {
        return;
    };
    let directory = std::path::PathBuf::from(windows).join("Fonts");
    let Some(bytes) = ["georgiab.ttf", "timesbd.ttf"]
        .iter()
        .find_map(|name| std::fs::read(directory.join(name)).ok())
    else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("clean-serif".into(), egui::FontData::from_owned(bytes));
    fonts.families.insert(
        FontFamily::Name("clean-serif".into()),
        vec!["clean-serif".into()],
    );
    ctx.set_fonts(fonts);
}

pub(super) struct Session {
    started: Instant,
    held_since: Option<Instant>,
}

impl Session {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            held_since: None,
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, now: Instant) -> bool {
        let remaining = DURATION.saturating_sub(now.duration_since(self.started));
        if remaining.is_zero() {
            return true;
        }
        let area = ui.max_rect();
        let x = area.center().x;
        let y = area.top() + area.height() * 0.24;
        let ivory = Color32::from_rgb(248, 245, 232);
        let family = FontFamily::Name("clean-serif".into());
        let family = if ui.fonts(|f| f.families().contains(&family)) {
            family
        } else {
            FontFamily::Proportional
        };
        ui.painter().text(
            Pos2::new(x, y),
            Align2::CENTER_CENTER,
            QUOTE,
            FontId::new((area.width() / 28.0).clamp(16.0, 42.0), family),
            ivory,
        );

        let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
        let status = format!(
            "Clean Screen    {:02}:{:02} left    ·    Exit  Esc",
            seconds / 60,
            seconds % 60
        );
        ui.painter().text(
            Pos2::new(x, y + (area.height() * 0.095).clamp(32.0, 90.0)),
            Align2::CENTER_CENTER,
            status,
            FontId::proportional(15.0),
            Color32::from_rgb(205, 203, 190),
        );

        let width = (area.width() * 0.22).clamp(160.0, 268.0).min(area.width());
        let button = Rect::from_center_size(
            Pos2::new(x, area.bottom() - (area.height() * 0.10).clamp(32.0, 98.0)),
            Vec2::new(width, 48.0),
        );
        let response = ui
            .interact(button, ui.id().with("hold_exit"), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Hold to Exit")
        });
        let (pressed, down, focused) = ui.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.focused,
            )
        });
        if !down || !response.contains_pointer() || !focused {
            self.held_since = None;
        } else if pressed {
            self.held_since = Some(now);
        }
        let progress = self.held_since.map_or(0.0, |start| {
            now.duration_since(start).as_secs_f32() / HOLD.as_secs_f32()
        });
        ui.painter().rect_filled(
            button,
            24.0,
            if response.hovered() {
                Color32::from_gray(63)
            } else {
                Color32::from_gray(47)
            },
        );
        if progress > 0.0 {
            let mut clip = button;
            clip.max.x = clip.left() + clip.width() * progress.min(1.0);
            ui.painter()
                .with_clip_rect(clip)
                .rect_filled(button, 24.0, Color32::from_gray(94));
        }
        ui.painter().text(
            button.center(),
            Align2::CENTER_CENTER,
            "Hold to Exit",
            FontId::proportional(17.0),
            ivory,
        );
        let until_tick = remaining - Duration::from_secs(seconds - 1);
        ui.ctx()
            .request_repaint_after(if self.held_since.is_some() {
                Duration::from_millis(16)
            } else {
                until_tick
            });
        progress >= 1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countdown_and_hold_exit_respect_release_and_timeout() {
        let ctx = Context::default();
        let mut session = Session::new();
        let start = session.started;
        let target = Pos2::new(400.0, 540.0);
        let click = |pressed| egui::Event::PointerButton {
            pos: target,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let mut frame = |ms, events| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                events,
                ..Default::default()
            };
            let mut closed = false;
            let output = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        closed = session.show(ui, start + Duration::from_millis(ms));
                    });
            });
            let text = output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            (closed, text)
        };
        assert!(frame(0, vec![]).1.iter().any(|line| line.contains("01:30")));
        assert!(!frame(100, vec![egui::Event::PointerMoved(target), click(true)]).0);
        assert!(!frame(1100, vec![click(false)]).0);
        assert!(!frame(1900, vec![]).0);
        assert!(!frame(2000, vec![click(true)]).0);
        assert!(frame(3500, vec![]).0);
        assert!(frame(89999, vec![click(false)])
            .1
            .iter()
            .any(|line| line.contains("00:01")));
        assert!(frame(90000, vec![]).0);
    }
}
