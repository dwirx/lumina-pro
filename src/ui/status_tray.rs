#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum TrayAction {
    OpenCompact(Option<[i32; 2]>),
    OpenStatus,
    OpenCharging,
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
}

#[cfg(windows)]
mod native {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use windows::core::{w, Error, Result, PCWSTR};
    use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP,
        NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW,
        NOTIFYICONIDENTIFIER, NOTIFYICON_VERSION_4,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu,
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW,
        EndMenu, GetCursorPos, GetMessageW, GetWindowLongPtrW, IsWindow, KillTimer, PostMessageW,
        PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer,
        SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, UnregisterClassW, CREATESTRUCTW,
        GWLP_USERDATA, HICON, ICONINFO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG,
        MSGFLT_ALLOW, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
        WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP,
        WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::TrayAction;
    use crate::backend::charging::{PowerSourceKind, SnapshotSink};
    use crate::ui::charging_panel::{compact_rupiah, rupiah};

    const CLASS_NAME: PCWSTR = w!("LuminaProStatusTray");
    const ICON_ID: u32 = 1;
    const ANIMATION_TIMER: usize = 1;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_CPU: u32 = WM_APP + 2;
    const WM_TRAY_KEEP_AWAKE: u32 = WM_APP + 3;
    const WM_TRAY_POWER: u32 = WM_APP + 4;
    const NIN_KEYSELECT: u32 = NIN_SELECT + 1;
    const CPU_UNAVAILABLE: usize = 101;
    const OPEN_STATUS: usize = 1;
    const KEEP_SCREEN_ON: usize = 2;
    const CLEAN_SCREEN: usize = 3;
    const QUIT: usize = 4;
    const OPEN_CHARGING: usize = 5;

    #[derive(Default)]
    struct CommandTarget {
        hwnd: Mutex<isize>,
        power_tip: Mutex<String>,
    }

    impl CommandTarget {
        fn post(&self, message: u32, value: usize) -> bool {
            let target = self.hwnd.lock().unwrap_or_else(|e| e.into_inner());
            if *target != 0 {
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
    }

    #[test]
    #[ignore = "requires an interactive Windows notification area"]
    fn tray_selection_requests_the_monitor_panel() {
        let tray = StatusTray::new(egui::Context::default()).expect("Windows tray");
        let hwnd = HWND(*tray.commands.hwnd.lock().unwrap() as *mut c_void);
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
        registered: Cell<bool>,
        modern_events: Cell<bool>,
    }

    impl WindowState {
        fn emit(&self, action: TrayAction) {
            if self.events.send(action).is_ok() {
                self.ctx.request_repaint_of(egui::ViewportId::ROOT);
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
            for (dest, value) in data.szTip.iter_mut().zip(tooltip.encode_utf16()) {
                *dest = value;
            }
            data
        }

        fn register_icon(&self, hwnd: HWND) {
            let mut data = self.icon_data(hwnd);
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
            data.uCallbackMessage = WM_TRAY_CALLBACK;
            data.hIcon = self.icons[self.frame.get()].0;
            let registered = unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool();
            self.registered.set(registered);
            if registered {
                data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                self.modern_events
                    .set(unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool());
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
            self.registered
                .set(unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool());
        }

        fn update_cpu(&self, hwnd: HWND, value: usize) {
            let cpu = (value <= 100).then_some(value as u8);
            let previous = self.cpu.replace(cpu);
            if cpu == previous {
                return;
            }
            let interval = animation_interval(cpu);
            if interval != animation_interval(previous) {
                unsafe { SetTimer(hwnd, ANIMATION_TIMER, interval, None) };
            }
            self.update_tooltip(hwnd);
        }

        fn update_tooltip(&self, hwnd: HWND) {
            if self.registered.get() {
                let mut data = self.icon_data(hwnd);
                data.uFlags = NIF_TIP | NIF_SHOWTIP;
                self.registered
                    .set(unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool());
            }
        }

        fn keep_screen_on(&self, enabled: bool) {
            let mut flags = ES_CONTINUOUS;
            if enabled {
                flags |= ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
            }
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
            unsafe {
                let Ok(menu) = CreatePopupMenu() else { return };
                let checked = if self.keep_screen_on.get() {
                    MF_CHECKED
                } else {
                    MF_UNCHECKED
                };
                let _ = AppendMenuW(menu, MF_STRING, OPEN_STATUS, w!("Open Status"));
                let _ = AppendMenuW(menu, MF_STRING, OPEN_CHARGING, w!("Charging cost"));
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | checked,
                    KEEP_SCREEN_ON,
                    w!("Keep Screen On"),
                );
                let _ = AppendMenuW(menu, MF_STRING, CLEAN_SCREEN, w!("Clean Screen"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                let _ = AppendMenuW(menu, MF_STRING, QUIT, w!("Quit"));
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
                let action = match choice {
                    OPEN_STATUS => TrayAction::OpenStatus,
                    OPEN_CHARGING => TrayAction::OpenCharging,
                    KEEP_SCREEN_ON => TrayAction::ToggleKeepScreenOn,
                    CLEAN_SCREEN => TrayAction::CleanScreen,
                    QUIT => TrayAction::Quit,
                    _ => return,
                };
                self.emit(action);
            }
        }

        fn destroy(&self, hwnd: HWND) {
            *self
                .commands
                .hwnd
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = 0;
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
        let rect = unsafe { Shell_NotifyIconGetRect(&identifier) }.ok()?;
        Some([(rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2])
    }

    fn run_window(
        ctx: egui::Context,
        events: Sender<TrayAction>,
        commands: Arc<CommandTarget>,
        ready: SyncSender<()>,
    ) -> Result<()> {
        let state = WindowState {
            ctx,
            events,
            commands,
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            icons: (0..RUNNER_POSES.len())
                .map(create_runner_icon)
                .collect::<Result<Vec<_>>>()?,
            frame: Cell::new(0),
            cpu: Cell::new(None),
            keep_screen_on: Cell::new(false),
            registered: Cell::new(false),
            modern_events: Cell::new(false),
        };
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
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_TRAY_CALLBACK, MSGFLT_ALLOW, None);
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
            WM_TRAY_POWER => state.update_tooltip(hwnd),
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
}
