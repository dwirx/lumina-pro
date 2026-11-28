use egui::{Color32, ColorImage, TextureHandle, Ui, Vec2};

/// Shaded cloud bands for the disk-map and system-overview illustrations.
pub fn show(ui: &mut Ui, diameter: f32, sun: bool) {
    let id = egui::Id::new(("planet_art", sun));
    let handle = ui
        .ctx()
        .data(|d| d.get_temp::<TextureHandle>(id))
        .unwrap_or_else(|| {
            const N: usize = 192;
            let mut image = ColorImage::new([N, N], Color32::TRANSPARENT);
            for y in 0..N {
                for x in 0..N {
                    let u = (x as f32 + 0.5) * 2.0 / N as f32 - 1.0;
                    let v = (y as f32 + 0.5) * 2.0 / N as f32 - 1.0;
                    let rr = u * u + v * v;
                    if rr >= 1.0 {
                        continue;
                    }
                    let z = (1.0 - rr).sqrt();
                    let lat = v.asin();
                    let lon = u.atan2(z);
                    let wave = (lat * 24.0
                        + 1.4 * (lon * 3.0 + lat * 7.0).sin()
                        + 0.5 * (lon * 11.0 + lat * 18.0).sin())
                    .sin();
                    let fine = (lat * 113.0 + 2.2 * (lon * 7.0).sin()).sin();
                    let grain = ((x * 37 + y * 71 + x * y * 3) % 101) as f32 / 100.0;
                    let t = if sun {
                        (0.48 + 0.22 * wave + 0.22 * fine + 0.2 * grain).clamp(0.0, 1.0)
                    } else {
                        (0.53 + 0.26 * wave + 0.08 * fine + 0.1 * grain).clamp(0.0, 1.0)
                    };
                    let (dark, light) = if sun {
                        ([192., 65., 19.], [255., 226., 80.])
                    } else {
                        ([134., 74., 46.], [251., 234., 201.])
                    };
                    let shade = (0.45 + 0.54 * z - 0.14 * u - 0.14 * v).clamp(0.28, 1.0);
                    let channel = |i: usize| ((dark[i] + (light[i] - dark[i]) * t) * shade) as u8;
                    image[(x, y)] = Color32::from_rgba_unmultiplied(
                        channel(0),
                        channel(1),
                        channel(2),
                        ((1.0 - rr) * N as f32 * 128.).min(255.) as u8,
                    );
                }
            }
            let handle = ui
                .ctx()
                .load_texture("planet", image, egui::TextureOptions::LINEAR);
            ui.ctx().data_mut(|d| d.insert_temp(id, handle.clone()));
            handle
        });
    ui.image((handle.id(), Vec2::splat(diameter)));
}
