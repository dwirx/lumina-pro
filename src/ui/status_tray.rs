#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "tray actions are emitted only by the Windows native tray")
)]
pub enum TrayAction {
    OpenCompact(Option<[i32; 2]>),
    /// Restore and focus the main Lumina Pro window, optionally navigating to a named tab
    /// (`"controls"`, `"clean"`, `"system-cleanup"`, `"project-purge"`, `"apps"`, `"startup"`,
    /// `"optimize"`, `"analyze"`, `"status"`, `"charging"`, `"network"`, `"network:applications"`,
    /// `"storage"`).
    ShowMain(Option<&'static str>),
    ToggleRunInBackground,
    ToggleKeepScreenOn,
    KeepScreenOnChanged { enabled: bool, succeeded: bool },
    CleanScreen,
    Quit,
}

#[cfg(windows)]
pub use native::StatusTray;

#[cfg(not(windows))]
pub struct StatusTray;

#[cfg(not(windows))]
impl StatusTray {
    pub fn new(_: egui::Context) -> Option<Self> {
        None
    }

    pub fn cpu_sink(&self) -> impl Fn(Option<f32>) + Send + 'static {
        |_| {}
    }

    pub fn events(&self) -> impl Iterator<Item = TrayAction> + '_ {
        std::iter::empty()
    }

    pub fn power_sink(&self) -> crate::backend::charging::SnapshotSink {
        Box::new(|_| {})
    }

    pub fn set_keep_screen_on(&self, _: bool) -> bool {
        false
    }

    pub fn set_run_in_background(&self, _: bool) -> bool {
        false
    }

    pub fn sync_main_hwnd(&self) {}

    pub fn is_main_window_visible(&self) -> Option<bool> {
        None
    }

    pub fn restore_main_window(&self) {}

    pub fn hide_main_window_async(&self) {}

    pub fn show_balloon(&self, _: &str, _: &str) {}
}

#[cfg(windows)]
mod native {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use windows::core::{w, Error, Result, PCWSTR};
    use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, InvalidateRect, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DIB_RGB_COLORS,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::System::Threading::{
        AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId,
    };
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP,
        NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION,
        NIN_SELECT, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, NOTIFYICON_VERSION_4,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, BringWindowToTop, ChangeWindowMessageFilterEx, CreateIconIndirect,
        CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow,
        DispatchMessageW, EndMenu, EnumThreadWindows, EnumWindows, GetClassNameW, GetCursorPos,
        GetForegroundWindow, GetMessageW, GetWindowLongPtrW, GetWindowLongW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, KillTimer, PostMessageW,
        PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SendMessageTimeoutW,
        SetForegroundWindow, SetMenuDefaultItem, SetTimer, SetWindowLongPtrW, SetWindowPos,
        ShowWindowAsync, TrackPopupMenu, TranslateMessage, UnregisterClassW, CREATESTRUCTW,
        GWLP_USERDATA, GWL_EXSTYLE, GWL_STYLE, HICON, HWND_NOTOPMOST, HWND_TOPMOST, ICONINFO,
        MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, MSGFLT_ALLOW, SMTO_ABORTIFHUNG,
        SMTO_BLOCK, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_RESTORE, SW_SHOW,
        SW_SHOWNORMAL,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
        WM_GETTEXT, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE, WM_NCDESTROY, WM_NULL,
        WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
    };

    use super::TrayAction;
    use crate::backend::background::{
        decode_tab_wparam, WM_TRAY_ACTIVATE_MAIN, WM_TRAY_QUIT_FOR_RELAUNCH,
    };
    use crate::backend::charging::{PowerSourceKind, SnapshotSink};
    use crate::ui::charging_panel::{compact_rupiah, rupiah};

    const CLASS_NAME: PCWSTR = w!("LuminaProStatusTray");
    const ICON_ID: u32 = 1;
    const ANIMATION_TIMER: usize = 1;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_CPU: u32 = WM_APP + 2;
    const WM_TRAY_KEEP_AWAKE: u32 = WM_APP + 3;
    const WM_TRAY_POWER: u32 = WM_APP + 4;
    const WM_TRAY_BALLOON: u32 = WM_APP + 6;
    const WM_TRAY_RUN_IN_BG: u32 = WM_APP + 7;
    const NIN_KEYSELECT: u32 = NIN_SELECT + 1;
    const CPU_UNAVAILABLE: usize = 101;
    const OPEN_MAIN: usize = 1;
    const OPEN_CLEAN: usize = 2;
    const OPEN_STATUS: usize = 3;
    const OPEN_POWER_COST: usize = 4;
    const OPEN_NETWORK: usize = 5;
    const KEEP_SCREEN_ON: usize = 6;
    const CLEAN_SCREEN: usize = 7;
    const TOGGLE_RUN_IN_BG: usize = 8;
    const QUIT: usize = 9;

    #[derive(Default)]
    struct CommandTarget {
        hwnd: Mutex<isize>,
        main_hwnd: AtomicIsize,
        main_tid: AtomicU32,
        power_tip: Mutex<String>,
        balloon: Mutex<Option<(String, String)>>,
    }

    impl CommandTarget {
        fn post(&self, message: u32, value: usize) -> bool {
            let target = self.hwnd.lock().unwrap_or_else(|e| e.into_inner());
            if *target != 0 {
                // SAFETY: `*target` is a non-zero tray window HWND stored by `run_window` and cleared before destroy; `PostMessageW` safely fails if the window just closed.
                unsafe {
                    PostMessageW(
                        HWND(*target as *mut c_void),
                        message,
                        WPARAM(value),
                        LPARAM(0),
                    )
                    .is_ok()
                }
            } else {
                false
            }
        }

        fn close(&self) {
            let target = std::mem::take(&mut *self.hwnd.lock().unwrap_or_else(|e| e.into_inner()));
            if target != 0 {
                // SAFETY: `target` is the tray window HWND owned by this `StatusTray`; posting `WM_CLOSE` is thread-safe.
                unsafe {
                    let _ =
                        PostMessageW(HWND(target as *mut c_void), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    pub struct StatusTray {
        commands: Arc<CommandTarget>,
        events: Receiver<TrayAction>,
        worker: Option<JoinHandle<()>>,
    }

    impl StatusTray {
        pub fn new(ctx: egui::Context) -> Option<Self> {
            let commands = Arc::new(CommandTarget::default());
            // Capture the main UI thread ID immediately so window discovery never touches
            // background GPU/wgpu helper threads that lack a Win32 message loop.
            // SAFETY: `GetCurrentThreadId` has no preconditions and returns the calling thread ID.
            let ui_tid = unsafe { GetCurrentThreadId() };
            commands.main_tid.store(ui_tid, Ordering::Release);
            let thread_commands = Arc::clone(&commands);
            let (event_tx, events) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::sync_channel(0);
            let worker = thread::Builder::new()
                .name("status-tray".into())
                .spawn(move || {
                    let _ = run_window(ctx, event_tx, thread_commands, ready_tx);
                })
                .ok()?;
            ready_rx.recv().ok()?;
            Some(Self {
                commands,
                events,
                worker: Some(worker),
            })
        }

        pub fn cpu_sink(&self) -> impl Fn(Option<f32>) + Send + 'static {
            let commands = Arc::clone(&self.commands);
            move |cpu| {
                let cpu = cpu
                    .filter(|cpu| cpu.is_finite())
                    .map_or(CPU_UNAVAILABLE, |cpu| {
                        cpu.clamp(0.0, 100.0).round() as usize
                    });
                commands.post(WM_TRAY_CPU, cpu);
            }
        }

        pub fn events(&self) -> impl Iterator<Item = TrayAction> + '_ {
            self.events.try_iter()
        }

        pub fn power_sink(&self) -> SnapshotSink {
            let commands = Arc::clone(&self.commands);
            Box::new(move |snapshot| {
                let power = match snapshot.power_breakdown() {
                    Some(b) if b.source == PowerSourceKind::OnBattery => {
                        if b.battery_discharge_watts > 0.05 {
                            format!("On battery ({:.1} W)", b.battery_discharge_watts)
                        } else {
                            String::from("On battery")
                        }
                    }
                    Some(b) => {
                        let hr = if snapshot.live_cost_per_hour > 0.0 {
                            snapshot.live_cost_per_hour
                        } else {
                            b.hourly_cost(snapshot.settings.rate())
                        };
                        format!(
                            "{:.1} W ({}) · {}/hr",
                            b.wall_watts,
                            b.source.label(),
                            compact_rupiah(hr)
                        )
                    }
                    None => String::from("Wall power unavailable"),
                };
                let text = format!("{power} · Today {}", rupiah(snapshot.today.rupiah));
                let mut tip = commands.power_tip.lock().unwrap_or_else(|e| e.into_inner());
                if *tip != text {
                    *tip = text;
                    drop(tip);
                    commands.post(WM_TRAY_POWER, 0);
                }
            })
        }

        pub fn set_keep_screen_on(&self, enabled: bool) -> bool {
            self.commands.post(WM_TRAY_KEEP_AWAKE, usize::from(enabled))
        }

        pub fn set_run_in_background(&self, enabled: bool) -> bool {
            self.commands.post(WM_TRAY_RUN_IN_BG, usize::from(enabled))
        }

        /// Discovers and caches the main Lumina Pro Win32 window handle owned by the UI thread.
        pub fn sync_main_hwnd(&self) {
            let current = self.commands.main_hwnd.load(Ordering::Acquire);
            if current != 0 {
                // SAFETY: `IsWindow` safely validates any integer handle without dereferencing it.
                let valid = unsafe { IsWindow(HWND(current as *mut c_void)) }.as_bool();
                if valid {
                    return;
                }
            }
            let tray_hwnd = *self.commands.hwnd.lock().unwrap_or_else(|e| e.into_inner());
            let main_tid = self.commands.main_tid.load(Ordering::Acquire);
            if let Some(found) = find_main_window_for_current_process(tray_hwnd, main_tid) {
                self.commands.main_hwnd.store(found, Ordering::Release);
            }
        }

        /// Reports whether the cached Win32 main window is currently visible (`IsWindowVisible`).
        pub fn is_main_window_visible(&self) -> Option<bool> {
            self.sync_main_hwnd();
            let raw = self.commands.main_hwnd.load(Ordering::Acquire);
            if raw == 0 {
                return None;
            }
            let hwnd = HWND(raw as *mut c_void);
            // SAFETY: `IsWindow` validates `hwnd` before checking `IsWindowVisible`.
            unsafe {
                if IsWindow(hwnd).as_bool() {
                    Some(IsWindowVisible(hwnd).as_bool())
                } else {
                    None
                }
            }
        }

        /// Restores and foregrounds the main Win32 window asynchronously (prevents eframe/winit
        /// hidden-window wake stalls and cross-thread `ShowWindow` deadlocks).
        pub fn restore_main_window(&self) {
            self.sync_main_hwnd();
            let raw = self.commands.main_hwnd.load(Ordering::Acquire);
            if raw != 0 {
                restore_win32_window(HWND(raw as *mut c_void));
            }
        }

        /// Hides the main Win32 window asynchronously (`ShowWindowAsync(SW_HIDE)`) without
        /// blocking the calling thread, used to suppress `eframe`'s post-Frame-1 auto-show on `--background`.
        pub fn hide_main_window_async(&self) {
            self.sync_main_hwnd();
            let raw = self.commands.main_hwnd.load(Ordering::Acquire);
            if raw != 0 {
                let hwnd = HWND(raw as *mut c_void);
                // SAFETY: `IsWindow` validates `hwnd` before non-blocking `ShowWindowAsync(SW_HIDE)`.
                unsafe {
                    if IsWindow(hwnd).as_bool() {
                        let _ = ShowWindowAsync(hwnd, SW_HIDE);
                    }
                }
            }
        }

        /// Shows a native Windows tray balloon notification (`NIF_INFO` / `NIIF_INFO`).
        pub fn show_balloon(&self, title: &str, body: &str) {
            {
                let mut slot = self
                    .commands
                    .balloon
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *slot = Some((title.to_owned(), body.to_owned()));
            }
            self.commands.post(WM_TRAY_BALLOON, 0);
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows notification area"]
    fn tray_selection_requests_the_monitor_panel() {
        let tray = StatusTray::new(egui::Context::default()).expect("Windows tray");
        let hwnd = HWND(*tray.commands.hwnd.lock().unwrap() as *mut c_void);
        // SAFETY: `hwnd` is the live tray window handle created by `StatusTray::new` in this test.
        unsafe {
            PostMessageW(
                hwnd,
                WM_TRAY_CALLBACK,
                WPARAM(0),
                LPARAM(((ICON_ID << 16) | NIN_SELECT) as isize),
            )
            .unwrap();
        }
        assert!(matches!(
            tray.events.recv_timeout(std::time::Duration::from_secs(4)),
            Ok(TrayAction::OpenCompact(_))
        ));
    }

    impl Drop for StatusTray {
        fn drop(&mut self) {
            self.commands.close();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    struct WindowState {
        ctx: egui::Context,
        events: Sender<TrayAction>,
        commands: Arc<CommandTarget>,
        taskbar_created: u32,
        icons: Vec<TrayIcon>,
        frame: Cell<usize>,
        cpu: Cell<Option<u8>>,
        keep_screen_on: Cell<bool>,
        run_in_background: Cell<bool>,
        registered: Cell<bool>,
        modern_events: Cell<bool>,
    }

    impl WindowState {
        fn emit(&self, action: TrayAction) {
            if self.events.send(action).is_ok() {
                self.ctx.request_repaint_of(egui::ViewportId::ROOT);
                self.ctx.request_repaint();
            }
        }

        fn wake_main_loop(&self, tray_hwnd: HWND) {
            if let Some(main_hwnd) = self.resolve_main_hwnd(tray_hwnd) {
                // SAFETY: `main_hwnd` was validated by `IsWindow`; `InvalidateRect` + `PostMessageW(WM_NULL)`
                // safely wake a sleeping `winit` event loop without mutating window state.
                unsafe {
                    let _ = InvalidateRect(main_hwnd, None, BOOL(0));
                    let _ = PostMessageW(main_hwnd, WM_NULL, WPARAM(0), LPARAM(0));
                }
            }
        }

        fn base_icon_data(&self, hwnd: HWND) -> NOTIFYICONDATAW {
            NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: ICON_ID,
                ..Default::default()
            }
        }

        fn icon_data(&self, hwnd: HWND) -> NOTIFYICONDATAW {
            let mut data = self.base_icon_data(hwnd);
            let mut tooltip = match self.cpu.get() {
                Some(cpu) => format!("Lumina Pro Status · CPU {cpu}%"),
                None => "Lumina Pro Status".into(),
            };
            let power_tip = self
                .commands
                .power_tip
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !power_tip.is_empty() {
                tooltip.push('\n');
                tooltip.push_str(&power_tip);
            }
            encode_utf16_fixed(&mut data.szTip, &tooltip);
            data
        }

        fn resolve_main_hwnd(&self, tray_hwnd: HWND) -> Option<HWND> {
            let stored = self.commands.main_hwnd.load(Ordering::Acquire);
            if stored != 0 {
                let candidate = HWND(stored as *mut c_void);
                // SAFETY: `IsWindow` validates the cached handle before returning it.
                if unsafe { IsWindow(candidate) }.as_bool() {
                    return Some(candidate);
                }
            }
            let main_tid = self.commands.main_tid.load(Ordering::Acquire);
            let found = find_main_window_for_current_process(tray_hwnd.0 as isize, main_tid)?;
            self.commands.main_hwnd.store(found, Ordering::Release);
            Some(HWND(found as *mut c_void))
        }

        fn restore_main(&self, tray_hwnd: HWND, tab: Option<&'static str>) {
            // Emit ShowMain FIRST so `app.rs::update()` clears `hidden_in_background` before
            // the window's first paint arrives, preventing a blank frame race.
            self.emit(TrayAction::ShowMain(tab));
            if let Some(main_hwnd) = self.resolve_main_hwnd(tray_hwnd) {
                restore_win32_window(main_hwnd);
            }
            self.ctx.request_repaint_of(egui::ViewportId::ROOT);
            self.ctx.request_repaint();
        }

        fn request_quit(&self, tray_hwnd: HWND, show_if_hidden: bool) {
            self.emit(TrayAction::Quit);
            if let Some(main_hwnd) = self.resolve_main_hwnd(tray_hwnd) {
                // SAFETY: `main_hwnd` is a validated window handle; both requests are async.
                unsafe {
                    // eframe consumes Close on a frame, but a hidden window may not redraw.
                    if show_if_hidden && !IsWindowVisible(main_hwnd).as_bool() {
                        let _ = ShowWindowAsync(main_hwnd, SW_SHOW);
                    }
                    let _ = PostMessageW(main_hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                self.wake_main_loop(tray_hwnd);
            }
        }

        fn show_balloon_now(&self, hwnd: HWND) {
            let pending = self
                .commands
                .balloon
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let Some((title, body)) = pending else {
                return;
            };
            if !self.registered.get() {
                self.register_icon(hwnd);
            }
            if !self.registered.get() {
                return;
            }
            let mut data = self.base_icon_data(hwnd);
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = NIIF_INFO;
            encode_utf16_fixed(&mut data.szInfoTitle, &title);
            encode_utf16_fixed(&mut data.szInfo, &body);
            // SAFETY: `data` has `cbSize` set and NUL-terminated UTF-16 title/body buffers for live `hwnd`.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }

        fn register_icon(&self, hwnd: HWND) {
            let mut data = self.icon_data(hwnd);
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
            data.uCallbackMessage = WM_TRAY_CALLBACK;
            data.hIcon = self.icons[self.frame.get()].0;
            // SAFETY: `data` has `cbSize` set and references a live `hwnd` and owned `HICON`.
            let registered = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
            self.registered.set(registered);
            if registered {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                // SAFETY: `data` describes the just-registered tray icon on this same `hwnd`.
                let modern = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool();
                self.modern_events.set(modern);
            }
        }

        fn tick(&self, hwnd: HWND) {
            if !self.registered.get() {
                self.register_icon(hwnd);
                return;
            }
            if self.cpu.get().is_none() {
                return;
            }
            let frame = (self.frame.get() + 1) % self.icons.len();
            self.frame.set(frame);
            let mut data = self.base_icon_data(hwnd);
            data.uFlags = NIF_ICON;
            data.hIcon = self.icons[frame].0;
            // SAFETY: `data` has valid `cbSize`, live `hwnd`, and owned `HICON` from `self.icons`.
            let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
            self.registered.set(ok);
        }

        fn update_cpu(&self, hwnd: HWND, value: usize) {
            let cpu = (value <= 100).then_some(value as u8);
            let previous = self.cpu.replace(cpu);
            if cpu == previous {
                return;
            }
            let interval = animation_interval(cpu);
            if interval != animation_interval(previous) {
                // SAFETY: `hwnd` is the tray window owned by this thread; `SetTimer` replaces the existing timer ID.
                unsafe { SetTimer(hwnd, ANIMATION_TIMER, interval, None) };
            }
            self.update_tooltip(hwnd);
        }

        fn update_tooltip(&self, hwnd: HWND) {
            if self.registered.get() {
                let mut data = self.icon_data(hwnd);
                data.uFlags = NIF_TIP | NIF_SHOWTIP;
                // SAFETY: `data` is fully initialized with NUL-terminated UTF-16 `szTip` for live `hwnd`.
                let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool();
                self.registered.set(ok);
            }
        }

        fn keep_screen_on(&self, enabled: bool) {
            let mut flags = ES_CONTINUOUS;
            if enabled {
                flags |= ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
            }
            // SAFETY: `SetThreadExecutionState` updates only this thread's power-management flags.
            let succeeded = unsafe { SetThreadExecutionState(flags) }.0 != 0;
            if succeeded {
                self.keep_screen_on.set(enabled);
            }
            self.emit(TrayAction::KeepScreenOnChanged {
                enabled: self.keep_screen_on.get(),
                succeeded,
            });
        }

        fn handle_callback(&self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
            let modern = self.modern_events.get();
            let event = if modern {
                (lparam.0 & 0xffff) as u32
            } else {
                lparam.0 as u32
            };
            match (modern, event) {
                (true, NIN_SELECT | NIN_KEYSELECT) | (false, WM_LBUTTONUP) => {
                    let position =
                        icon_position(hwnd).or_else(|| cursor_position().map(|p| [p.x, p.y]));
                    self.emit(TrayAction::OpenCompact(position));
                    self.wake_main_loop(hwnd);
                }
                (_, WM_LBUTTONDBLCLK) => {
                    self.restore_main(hwnd, None);
                }
                (_, WM_CONTEXTMENU) => {
                    // Windows packs the icon anchor coordinates in wParam for version 4.
                    let x = wparam.0 as u16 as i16 as i32;
                    let y = (wparam.0 >> 16) as u16 as i16 as i32;
                    let position = if !modern || (x, y) == (-1, -1) {
                        icon_position(hwnd)
                            .map(|[x, y]| POINT { x, y })
                            .or_else(cursor_position)
                    } else {
                        Some(POINT { x, y })
                    };
                    if let Some(position) = position {
                        self.open_menu(hwnd, position);
                    }
                }
                (false, WM_RBUTTONUP) => {
                    if let Some(position) = cursor_position() {
                        self.open_menu(hwnd, position);
                    }
                }
                _ => {}
            }
        }

        fn open_menu(&self, hwnd: HWND, position: POINT) {
            // SAFETY: Creates a transient popup menu on the tray UI thread for live `hwnd`,
            // displays it with `TrackPopupMenu`, and destroys it before returning.
            unsafe {
                let Ok(menu) = CreatePopupMenu() else { return };
                let checked = if self.keep_screen_on.get() {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
                let bg_checked = if self.run_in_background.get() {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
                let _ = AppendMenuW(menu, MF_STRING, OPEN_MAIN, w!("Open Lumina Pro"));
                let _ = SetMenuDefaultItem(menu, OPEN_MAIN as u32, 0);
                let _ = AppendMenuW(menu, MF_STRING, OPEN_CLEAN, w!("Clean"));
                let _ = AppendMenuW(menu, MF_STRING, OPEN_STATUS, w!("Status"));
                let _ = AppendMenuW(menu, MF_STRING, OPEN_POWER_COST, w!("Power Cost"));
                let _ = AppendMenuW(menu, MF_STRING, OPEN_NETWORK, w!("Network"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | bg_checked,
                    TOGGLE_RUN_IN_BG,
                    w!("Run in Background"),
                );
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | checked,
                    KEEP_SCREEN_ON,
                    w!("Keep Screen On"),
                );
                let _ = AppendMenuW(menu, MF_STRING, CLEAN_SCREEN, w!("Clean Screen"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                let _ = AppendMenuW(menu, MF_STRING, QUIT, w!("Quit Lumina Pro"));
                let _ = SetForegroundWindow(hwnd);
                let choice = TrackPopupMenu(
                    menu,
                    TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                    position.x,
                    position.y,
                    0,
                    hwnd,
                    None,
                )
                .0 as usize;
                let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
                let _ = DestroyMenu(menu);
                let _ = Shell_NotifyIconW(NIM_SETFOCUS, &self.base_icon_data(hwnd));
                match choice {
                    OPEN_MAIN => self.restore_main(hwnd, None),
                    OPEN_CLEAN => self.restore_main(hwnd, Some("clean")),
                    OPEN_STATUS => self.restore_main(hwnd, Some("status")),
                    OPEN_POWER_COST => self.restore_main(hwnd, Some("charging")),
                    OPEN_NETWORK => self.restore_main(hwnd, Some("network")),
                    TOGGLE_RUN_IN_BG => {
                        let next = !self.run_in_background.get();
                        self.run_in_background.set(next);
                        self.emit(TrayAction::ToggleRunInBackground);
                        if !next {
                            if let Some(main_hwnd) = self.resolve_main_hwnd(hwnd) {
                                restore_win32_window(main_hwnd);
                            }
                        } else {
                            self.wake_main_loop(hwnd);
                        }
                    }
                    KEEP_SCREEN_ON => {
                        self.emit(TrayAction::ToggleKeepScreenOn);
                        self.wake_main_loop(hwnd);
                    }
                    CLEAN_SCREEN => {
                        self.emit(TrayAction::CleanScreen);
                        self.wake_main_loop(hwnd);
                    }
                    QUIT => self.request_quit(hwnd, true),
                    _ => {}
                }
            }
        }

        fn destroy(&self, hwnd: HWND) {
            *self
                .commands
                .hwnd
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = 0;
            // SAFETY: Runs during `WM_DESTROY` for `hwnd`; cleans up timer, tray icon, execution state, and posts quit.
            unsafe {
                let _ = KillTimer(hwnd, ANIMATION_TIMER);
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.base_icon_data(hwnd));
                if self.keep_screen_on.get() {
                    let _ = SetThreadExecutionState(ES_CONTINUOUS);
                }
                PostQuitMessage(0);
            }
        }
    }

    fn animation_interval(cpu: Option<u8>) -> u32 {
        match cpu {
            None => 1000,
            Some(0..=9) => 650,
            Some(10..=39) => 400,
            Some(40..=69) => 250,
            Some(_) => 140,
        }
    }

    fn cursor_position() -> Option<POINT> {
        let mut point = POINT::default();
        // SAFETY: `point` is a valid stack-allocated `POINT` out-parameter.
        unsafe { GetCursorPos(&mut point) }.ok()?;
        Some(point)
    }

    fn icon_position(hwnd: HWND) -> Option<[i32; 2]> {
        let identifier = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        };
        // SAFETY: `identifier.cbSize` matches `NOTIFYICONIDENTIFIER` and `hwnd` is the tray window.
        let rect = unsafe { Shell_NotifyIconGetRect(&identifier) }.ok()?;
        Some([(rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2])
    }

    fn run_window(
        ctx: egui::Context,
        events: Sender<TrayAction>,
        commands: Arc<CommandTarget>,
        ready: SyncSender<()>,
    ) -> Result<()> {
        // SAFETY: `RegisterWindowMessageW` takes a static NUL-terminated UTF-16 literal.
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        let state = WindowState {
            ctx,
            events,
            commands,
            taskbar_created,
            icons: (0..RUNNER_POSES.len())
                .map(create_runner_icon)
                .collect::<Result<Vec<_>>>()?,
            frame: Cell::new(0),
            cpu: Cell::new(None),
            keep_screen_on: Cell::new(false),
            run_in_background: Cell::new(true),
            registered: Cell::new(false),
            modern_events: Cell::new(false),
        };
        // SAFETY: Registers the tray window class, stores `&state` in `GWLP_USERDATA` until `WM_NCDESTROY`,
        // runs the Win32 message loop on this thread, and unregisters the class after window destruction.
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(PCWSTR::null())?.0);
            let class = WNDCLASSW {
                hInstance: instance,
                lpszClassName: CLASS_NAME,
                lpfnWndProc: Some(window_proc),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(Error::from_win32());
            }
            // This hidden top-level window receives Explorer's TaskbarCreated broadcast.
            // The borrowed state remains in this stack frame until the window is destroyed.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS_NAME,
                CLASS_NAME,
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                instance,
                Some((&state as *const WindowState).cast()),
            );
            if let Ok(hwnd) = hwnd {
                // Explorer usually runs unelevated, including when Lumina was relaunched as admin.
                // Also allow single-instance activation from an unelevated secondary launch.
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_TRAY_CALLBACK, MSGFLT_ALLOW, None);
                let _ =
                    ChangeWindowMessageFilterEx(hwnd, WM_TRAY_ACTIVATE_MAIN, MSGFLT_ALLOW, None);
                let _ = ChangeWindowMessageFilterEx(
                    hwnd,
                    WM_TRAY_QUIT_FOR_RELAUNCH,
                    MSGFLT_ALLOW,
                    None,
                );
                if state.taskbar_created != 0 {
                    let _ = ChangeWindowMessageFilterEx(
                        hwnd,
                        state.taskbar_created,
                        MSGFLT_ALLOW,
                        None,
                    );
                }
                *state
                    .commands
                    .hwnd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = hwnd.0 as isize;
                if ready.send(()).is_ok() {
                    state.register_icon(hwnd);
                    SetTimer(hwnd, ANIMATION_TIMER, animation_interval(None), None);
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                if IsWindow(hwnd).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
            }
            let _ = UnregisterClassW(CLASS_NAME, instance);
            hwnd.map(|_| ())
        }
    }

    // SAFETY: Standard Win32 `WNDPROC` callback invoked on the tray thread; `lpCreateParams`
    // and `GWLP_USERDATA` point to `WindowState` alive on `run_window`'s stack until `WM_NCDESTROY`.
    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowState;
        let Some(state) = state.as_ref() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };
        match msg {
            WM_TRAY_CALLBACK => state.handle_callback(hwnd, wparam, lparam),
            WM_TRAY_CPU => state.update_cpu(hwnd, wparam.0),
            WM_TRAY_KEEP_AWAKE => state.keep_screen_on(wparam.0 != 0),
            WM_TRAY_RUN_IN_BG => state.run_in_background.set(wparam.0 != 0),
            WM_TRAY_POWER => state.update_tooltip(hwnd),
            WM_TRAY_ACTIVATE_MAIN => {
                let tab = decode_tab_wparam(wparam.0);
                state.restore_main(hwnd, tab);
            }
            WM_TRAY_QUIT_FOR_RELAUNCH => state.request_quit(hwnd, false),
            WM_TRAY_BALLOON => state.show_balloon_now(hwnd),
            WM_TIMER if wparam.0 == ANIMATION_TIMER => state.tick(hwnd),
            WM_CLOSE => {
                let _ = EndMenu();
                let _ = DestroyWindow(hwnd);
            }
            WM_DESTROY => state.destroy(hwnd),
            message if message != 0 && message == state.taskbar_created => {
                state.register_icon(hwnd)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
        }
        LRESULT(0)
    }

    struct TrayIcon(HICON);

    impl Drop for TrayIcon {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned `HICON` created by `CreateIconIndirect`, destroyed once on drop.
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }

    const SIZE: i32 = 32;
    const RUNNER_POSES: [[[i32; 2]; 8]; 4] = [
        [
            [11, 16],
            [7, 13],
            [22, 15],
            [25, 12],
            [12, 23],
            [7, 25],
            [22, 21],
            [24, 25],
        ],
        [
            [13, 16],
            [14, 19],
            [22, 12],
            [25, 9],
            [12, 23],
            [9, 20],
            [19, 24],
            [17, 28],
        ],
        [
            [14, 14],
            [10, 16],
            [22, 16],
            [21, 19],
            [21, 20],
            [25, 23],
            [12, 23],
            [7, 25],
        ],
        [
            [13, 16],
            [14, 19],
            [22, 12],
            [25, 9],
            [19, 24],
            [17, 28],
            [12, 23],
            [9, 20],
        ],
    ];

    fn create_runner_icon(frame: usize) -> Result<TrayIcon> {
        let mut pixels = [[0u32; SIZE as usize]; SIZE as usize];
        paint_dot(&mut pixels, [15, 15], 15, 0xff102937);
        paint_dot(&mut pixels, [20, 7], 3, 0xffa6ffd8);
        let shoulder = [17, 13];
        let hip = [14, 19];
        paint_line(&mut pixels, shoulder, hip);
        let [elbow_a, hand_a, elbow_b, hand_b, knee_a, foot_a, knee_b, foot_b] =
            RUNNER_POSES[frame];
        for (start, joint, end) in [
            (shoulder, elbow_a, hand_a),
            (shoulder, elbow_b, hand_b),
            (hip, knee_a, foot_a),
            (hip, knee_b, foot_b),
        ] {
            paint_line(&mut pixels, start, joint);
            paint_line(&mut pixels, joint, end);
        }
        let bitmap = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE,
                biHeight: -SIZE,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: `CreateDIBSection` allocates a `SIZE * SIZE * 4` byte buffer at `bits` matching `pixels`,
        // `mask_bits` holds `SIZE * SIZE / 8` bytes for the 1bpp mask, and both temporary GDI bitmaps are deleted.
        unsafe {
            let mut bits = std::ptr::null_mut();
            let color = CreateDIBSection(None, &bitmap, DIB_RGB_COLORS, &mut bits, None, 0)?;
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast(), pixels.len());
            let mask_bits = [0u8; (SIZE * SIZE / 8) as usize];
            let mask = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bits.as_ptr().cast()));
            let icon = if mask.is_invalid() {
                Err(Error::from_win32())
            } else {
                let icon = CreateIconIndirect(&ICONINFO {
                    fIcon: BOOL(1),
                    hbmMask: mask,
                    hbmColor: color,
                    ..Default::default()
                });
                let _ = DeleteObject(mask);
                icon
            };
            let _ = DeleteObject(color);
            icon.map(TrayIcon)
        }
    }

    fn paint_dot(
        pixels: &mut [[u32; SIZE as usize]; SIZE as usize],
        [x, y]: [i32; 2],
        radius: i32,
        color: u32,
    ) {
        for row in (y - radius).max(0)..=(y + radius).min(SIZE - 1) {
            for col in (x - radius).max(0)..=(x + radius).min(SIZE - 1) {
                if (row - y).pow(2) + (col - x).pow(2) <= radius.pow(2) {
                    pixels[row as usize][col as usize] = color;
                }
            }
        }
    }

    fn paint_line(
        pixels: &mut [[u32; SIZE as usize]; SIZE as usize],
        [x, y]: [i32; 2],
        [end_x, end_y]: [i32; 2],
    ) {
        let steps = (end_x - x).abs().max((end_y - y).abs()).max(1);
        for step in 0..=steps {
            let position = [
                x + (end_x - x) * step / steps,
                y + (end_y - y) * step / steps,
            ];
            paint_dot(pixels, position, 1, 0xffa6ffd8);
        }
    }

    fn encode_utf16_fixed(dest: &mut [u16], text: &str) {
        dest.fill(0);
        let max_chars = dest.len().saturating_sub(1);
        for (slot, unit) in dest.iter_mut().take(max_chars).zip(text.encode_utf16()) {
            *slot = unit;
        }
    }

    fn restore_win32_window(hwnd: HWND) {
        // SAFETY: `IsWindow` validates `hwnd` before non-blocking `ShowWindowAsync`, `SetWindowPos`,
        // `AttachThreadInput` (paired detach), `BringWindowToTop`, `SetForegroundWindow`, and `WM_NULL`.
        unsafe {
            if !IsWindow(hwnd).as_bool() {
                return;
            }
            let cmd = if IsIconic(hwnd).as_bool() {
                SW_RESTORE
            } else if !IsWindowVisible(hwnd).as_bool() {
                SW_SHOWNORMAL
            } else {
                SW_SHOW
            };
            let _ = ShowWindowAsync(hwnd, cmd);
            let _ = ShowWindowAsync(hwnd, SW_SHOW);

            // Elevate cleanly past Windows 11 foreground lock via paired AttachThreadInput
            // and a transient TOPMOST -> NOTOPMOST z-order nudge.
            let fg_hwnd = GetForegroundWindow();
            let fg_tid = if !fg_hwnd.0.is_null() {
                GetWindowThreadProcessId(fg_hwnd, None)
            } else {
                0
            };
            let target_tid = GetWindowThreadProcessId(hwnd, None);
            let current_tid = GetCurrentThreadId();
            let attached_fg =
                fg_tid != 0 && fg_tid != current_tid && AttachThreadInput(current_tid, fg_tid, BOOL(1)).as_bool();
            let attached_target = target_tid != 0
                && target_tid != current_tid
                && AttachThreadInput(current_tid, target_tid, BOOL(1)).as_bool();

            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);

            if attached_target {
                let _ = AttachThreadInput(current_tid, target_tid, BOOL(0));
            }
            if attached_fg {
                let _ = AttachThreadInput(current_tid, fg_tid, BOOL(0));
            }

            let _ = InvalidateRect(hwnd, None, BOOL(0));
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        }
    }

    fn is_main_window_style(style: u32, ex_style: u32) -> bool {
        (ex_style & WS_EX_TOOLWINDOW.0) == 0
            && (style & WS_OVERLAPPEDWINDOW.0) == WS_OVERLAPPEDWINDOW.0
    }

    fn is_ignored_driver_class(class_name: &str) -> bool {
        let lower = class_name.to_ascii_lowercase();
        lower.starts_with("wgpu")
            || lower.starts_with("nvopengl")
            || lower == "luminaprostatustray"
    }

    struct EnumMainSearch {
        pid: u32,
        target_tid: u32,
        exclude_hwnd: isize,
        found: isize,
    }

    fn find_main_window_for_current_process(exclude_hwnd: isize, main_tid: u32) -> Option<isize> {
        // SAFETY: `GetCurrentProcessId` is always safe; `EnumThreadWindows` / `EnumWindows`
        // invoke our callback synchronously while `search` lives on this stack frame.
        unsafe {
            let mut search = EnumMainSearch {
                pid: GetCurrentProcessId(),
                target_tid: main_tid,
                exclude_hwnd,
                found: 0,
            };
            if main_tid != 0 {
                let _ = EnumThreadWindows(
                    main_tid,
                    Some(enum_main_window_proc),
                    LPARAM((&mut search as *mut EnumMainSearch) as isize),
                );
            }
            if search.found == 0 {
                search.target_tid = 0;
                let _ = EnumWindows(
                    Some(enum_main_window_proc),
                    LPARAM((&mut search as *mut EnumMainSearch) as isize),
                );
            }
            (search.found != 0).then_some(search.found)
        }
    }

    // SAFETY: Standard Win32 `WNDENUMPROC` invoked synchronously by `EnumThreadWindows` / `EnumWindows`
    // with `lparam` pointing to a valid `EnumMainSearch` on `find_main_window_for_current_process`'s stack.
    unsafe extern "system" fn enum_main_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let search = &mut *(lparam.0 as *mut EnumMainSearch);
        if hwnd.0 as isize == search.exclude_hwnd {
            return BOOL(1);
        }
        let mut window_pid = 0u32;
        let window_tid = GetWindowThreadProcessId(hwnd, Some(&mut window_pid));
        if window_pid != search.pid {
            return BOOL(1);
        }
        if search.target_tid != 0 && window_tid != search.target_tid {
            return BOOL(1);
        }
        // Require ALL WS_OVERLAPPEDWINDOW bits (rejects wgpu/OpenGL dummy windows like 0x04C00000).
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if !is_main_window_style(style, ex_style) {
            return BOOL(1);
        }
        // Kernel-only class lookup (never sends a message) to skip GPU driver helper windows.
        let mut class_buf = [0u16; 96];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if is_ignored_driver_class(&class_name) {
                return BOOL(1);
            }
        }
        // NEVER call blocking GetWindowTextLengthW/GetWindowTextW cross-thread inside the same
        // process (can deadlock on threads without a message loop). Always use SendMessageTimeoutW.
        let mut title_buf = [0u16; 64];
        let mut copied: usize = 0;
        let ok = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXT,
            WPARAM(title_buf.len()),
            LPARAM(title_buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            50,
            Some(&mut copied),
        );
        if ok.0 != 0 && copied > 0 && copied < title_buf.len() {
            let title = String::from_utf16_lossy(&title_buf[..copied]);
            if title == "Lumina Pro" {
                search.found = hwnd.0 as isize;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    #[cfg(test)]
    mod unit_tests {
        use super::*;

        #[test]
        fn main_window_style_filter_rejects_wgpu_dummy_and_accepts_overlapped_window() {
            // Live wgpu Device Class dummy window observed with WS_CAPTION only (0x04C0_0000).
            assert!(!is_main_window_style(0x04C0_0000, 0));
            // Real winit/eframe top-level overlapped window (0x06CF_0000).
            assert!(is_main_window_style(0x06CF_0000, 0));
            // Toolwindow overlays must be rejected even if overlapped bits are set.
            assert!(!is_main_window_style(0x06CF_0000, WS_EX_TOOLWINDOW.0));

            assert!(is_ignored_driver_class("wgpu Device Class 1234"));
            assert!(is_ignored_driver_class("NVOpenGLPbuffer"));
            assert!(is_ignored_driver_class("LuminaProStatusTray"));
            assert!(!is_ignored_driver_class("Window Class"));
        }

        #[test]
        fn activation_tab_codes_match_backend_contract() {
            assert_eq!(decode_tab_wparam(0), None);
            assert_eq!(decode_tab_wparam(1), Some("controls"));
            assert_eq!(decode_tab_wparam(2), Some("clean"));
            assert_eq!(decode_tab_wparam(3), Some("apps"));
            assert_eq!(decode_tab_wparam(4), Some("optimize"));
            assert_eq!(decode_tab_wparam(5), Some("analyze"));
            assert_eq!(decode_tab_wparam(6), Some("status"));
            assert_eq!(decode_tab_wparam(7), Some("charging"));
            assert_eq!(decode_tab_wparam(8), Some("network"));
            assert_eq!(decode_tab_wparam(9), Some("storage"));
            assert_eq!(decode_tab_wparam(10), Some("system-cleanup"));
            assert_eq!(decode_tab_wparam(99), None);
        }

        #[test]
        fn encode_utf16_fixed_preserves_nul_terminator() {
            let mut buf = [0xFFFFu16; 6];
            encode_utf16_fixed(&mut buf, "Lumina Pro");
            assert_eq!(buf[5], 0);
            assert_eq!(String::from_utf16_lossy(&buf[..5]), "Lumin");

            let mut small = [0xFFFFu16; 16];
            encode_utf16_fixed(&mut small, "Hi");
            assert_eq!(small[0], 'H' as u16);
            assert_eq!(small[1], 'i' as u16);
            assert_eq!(small[2], 0);
        }
    }
}
