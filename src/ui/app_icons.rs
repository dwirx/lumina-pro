use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};

use crate::backend::apps::IconSource;
use egui::{Color32, ColorImage, Context, Pos2, Rect, TextureHandle, Ui, Vec2};

type Request = (IconSource, Context);
type Reply = (IconSource, Option<ColorImage>);

struct Cache {
    requests: mpsc::SyncSender<Request>,
    replies: mpsc::Receiver<Reply>,
    entries: HashMap<IconSource, (Option<TextureHandle>, u64)>,
    pending: std::collections::HashSet<IconSource>,
    generation: u64,
}

impl Default for Cache {
    fn default() -> Self {
        let (requests, receive) = mpsc::sync_channel::<Request>(64);
        let (send, replies) = mpsc::channel();
        std::thread::spawn(move || {
            #[cfg(windows)]
            let _apartment = native::Apartment::new();
            while let Ok((source, ctx)) = receive.recv() {
                #[cfg(windows)]
                let image = native::load(&source);
                #[cfg(not(windows))]
                let image = None;
                if send.send((source, image)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self {
            requests,
            replies,
            entries: HashMap::new(),
            pending: Default::default(),
            generation: 0,
        }
    }
}

fn texture(ctx: &Context, source: &IconSource) -> Option<TextureHandle> {
    let cache = ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<Arc<Mutex<Cache>>>(egui::Id::new("windows_application_icons"))
            .clone()
    });
    let mut cache = cache.lock().ok()?;
    cache.generation += 1;
    let generation = cache.generation;
    while let Ok((key, image)) = cache.replies.try_recv() {
        cache.pending.remove(&key);
        if cache.entries.len() >= 512 {
            let oldest = cache
                .entries
                .iter()
                .min_by_key(|(_, (_, age))| age)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                cache.entries.remove(&oldest);
            }
        }
        let handle = image
            .map(|image| ctx.load_texture("application icon", image, egui::TextureOptions::LINEAR));
        cache.entries.insert(key, (handle, generation));
    }
    if let Some((handle, age)) = cache.entries.get_mut(source) {
        *age = generation;
        return handle.clone();
    }
    if !cache.pending.contains(source)
        && cache
            .requests
            .try_send((source.clone(), ctx.clone()))
            .is_ok()
    {
        cache.pending.insert(source.clone());
    }
    None
}

pub fn paint(ui: &Ui, rect: Rect, name: &str, source: Option<&IconSource>) {
    let painter = ui.painter_at(rect);
    if let Some(handle) = source.and_then(|s| texture(ui.ctx(), s)) {
        painter.image(
            handle.id(),
            rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        let colors = [
            [49, 78, 106],
            [75, 65, 104],
            [42, 88, 79],
            [101, 71, 57],
            [66, 78, 107],
            [87, 65, 86],
        ];
        let hash = name.bytes().fold(0usize, |hash, b| {
            hash.wrapping_mul(31).wrapping_add(b as usize)
        });
        let [r, g, b] = colors[hash % colors.len()];
        painter.rect_filled(rect, rect.width() * 0.23, Color32::from_rgb(r, g, b));
        let initial = name
            .chars()
            .find(|c| c.is_alphanumeric())
            .unwrap_or('•')
            .to_uppercase()
            .to_string();
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            initial,
            egui::FontId::proportional(rect.height() * 0.67),
            Color32::WHITE,
        );
    }
}

pub fn show(ui: &mut Ui, side: f32, name: &str, source: Option<&IconSource>) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(side), egui::Sense::hover());
    paint(ui, rect, name, source);
}

#[cfg(windows)]
mod native {
    use super::*;
    use std::{
        ffi::OsStr,
        mem::size_of,
        os::windows::ffi::OsStrExt,
        path::{Component, Prefix},
    };
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::SIZE,
            Graphics::Gdi::*,
            System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED},
            UI::{
                Shell::*,
                WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO},
            },
        },
    };

    pub struct Apartment(bool);
    impl Apartment {
        pub fn new() -> Self {
            // SAFETY: Initializes a single-threaded COM apartment for Shell icon extraction on this thread.
            Self(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
        }
    }
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Only called when `CoInitializeEx` succeeded on this same thread.
                unsafe { CoUninitialize() }
            }
        }
    }
    struct Bitmap(HBITMAP);
    impl Drop for Bitmap {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned non-null GDI HBITMAP handle released once on drop.
                let _ = unsafe { DeleteObject(self.0) };
            }
        }
    }
    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain([0]).collect()
    }

    pub fn load(source: &IconSource) -> Option<ColorImage> {
        match source {
            IconSource::File(path, index) => {
                if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
                    || !path.is_absolute()
                {
                    return None;
                }
                let wide = wide(path.as_os_str());
                let mut icon = HICON::default();
                // SAFETY: `wide` is NUL-terminated UTF-16 and `icon` is a valid stack out-param.
                unsafe {
                    SHDefExtractIconW(PCWSTR(wide.as_ptr()), *index, 0, Some(&mut icon), None, 48)
                }
                .ok()
                .ok()?;
                if icon.is_invalid() {
                    return None;
                }
                let mut info = ICONINFO::default();
                // SAFETY: `icon` is a valid HICON returned by `SHDefExtractIconW` and `info` is stack-allocated.
                let result = unsafe { GetIconInfo(icon, &mut info) };
                // SAFETY: `icon` is owned by this function and destroyed exactly once after `GetIconInfo`.
                let _ = unsafe { DestroyIcon(icon) };
                result.ok()?;
                let color = Bitmap(info.hbmColor);
                let mask = Bitmap(info.hbmMask);
                let (size, mut pixels) = read_bitmap(&color)?;
                if pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
                    let (mask_size, mask_pixels) = read_bitmap(&mask)?;
                    if mask_size != size {
                        return None;
                    }
                    for (pixel, mask) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(mask_pixels.as_chunks::<4>().0)
                    {
                        pixel[3] = if mask[0] == 0 { 255 } else { 0 };
                        if pixel[3] == 0 {
                            pixel.fill(0);
                        }
                    }
                }
                Some(ColorImage::from_rgba_premultiplied(size, &pixels))
            }
            IconSource::Store(id) => {
                let name = wide(OsStr::new(&format!("shell:AppsFolder\\{id}")));
                // SAFETY: `name` is NUL-terminated UTF-16 and COM is initialized on the worker thread.
                let factory: IShellItemImageFactory =
                    unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }.ok()?;
                // SAFETY: `factory` is a valid COM interface pointer returning an owned HBITMAP on success.
                let bitmap = Bitmap(
                    unsafe { factory.GetImage(SIZE { cx: 48, cy: 48 }, SIIGBF_ICONONLY) }.ok()?,
                );
                let (size, pixels) = read_bitmap(&bitmap)?;
                Some(ColorImage::from_rgba_premultiplied(size, &pixels))
            }
        }
    }

    fn read_bitmap(bitmap: &Bitmap) -> Option<([usize; 2], Vec<u8>)> {
        let mut object = BITMAP::default();
        // SAFETY: `bitmap.0` is a valid HBITMAP and `object` has exact size `size_of::<BITMAP>()`.
        if unsafe {
            GetObjectW(
                bitmap.0,
                size_of::<BITMAP>() as i32,
                Some((&mut object as *mut BITMAP).cast()),
            )
        } == 0
        {
            return None;
        }
        let (w, h) = (object.bmWidth, object.bmHeight);
        if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
            return None;
        }
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        // SAFETY: Creating a memory DC compatible with the screen requires no external pointers.
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return None;
        }
        // SAFETY: `pixels` holds `w * h * 4` bytes matching the 32bpp `BITMAPINFO` header and valid `dc`/`bitmap.0`.
        let lines = unsafe {
            GetDIBits(
                dc,
                bitmap.0,
                0,
                h as u32,
                Some(pixels.as_mut_ptr().cast()),
                &mut info,
                DIB_RGB_COLORS,
            )
        };
        // SAFETY: `dc` was created by `CreateCompatibleDC` above and is deleted once here.
        let _ = unsafe { DeleteDC(dc) };
        if lines != h {
            return None;
        }
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        Some(([w as usize, h as usize], pixels))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn extracts_visible_windows_explorer_icon() {
        let _apartment = native::Apartment::new();
        let windows = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let icon = native::load(&IconSource::File(windows.join("explorer.exe"), 0)).unwrap();
        assert!(icon.size[0] >= 16 && icon.size[1] >= 16);
        assert!(icon.pixels.iter().any(|pixel| pixel.a() == 255));
        assert!(icon.pixels.iter().any(|pixel| pixel.a() == 0));
    }
}
