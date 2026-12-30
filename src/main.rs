#![windows_subsystem = "windows"]
mod language;
mod log;
mod model;
mod platform;
mod render;
mod uninstall;
mod unzip;
mod update;

use model::{Event, Failure, Kind, Model, Phase};
use render::{Layout, Renderer, View, HEIGHT, INTRO, PORTAL_WIDTH, WIDTH};
use std::{
    cell::RefCell,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    time::Instant,
};
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{Com::*, LibraryLoader::*, Threading::WaitForSingleObject},
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

/// The button that installs, retries or opens the installed app.
const INSTALL: usize = 3;
/// A frame that fails is drawn again at once, so only the first few are logged.
const LOGGED_FRAME_FAILURES: u32 = 5;

struct App {
    renderer: Option<Renderer>,
    frame_failures: u32,
    model: Model,
    locale: language::Locale,
    previous: bool,
    checked: bool,
    start: Instant,
    hover: (f32, f32),
    pressed: Option<usize>,
    focus: Option<usize>,
    layout: Layout,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    stop: Arc<AtomicBool>,
    /// The verified download of a failed attempt, for the next one.
    kept: platform::Cache,
    software: bool,
    dpi: f32,
    progress: f32,
    active_step: f32,
    hover_amount: [f32; 4],
    check_amount: f32,
    error_amount: f32,
    /// Portal animation clock and its speed curve.
    portal: f32,
    speed: Ramp,
    /// Which content the text column shows, and when it last changed.
    content_key: u8,
    content_since: f32,
    last_tick: Instant,
    preview: bool,
    fixed_time: Option<f32>,
    capture: Option<PathBuf>,
    closing: bool,
    /// Started by the Electron app's updater: opens Hydra once it is installed.
    updating: bool,
}
impl App {
    fn new() -> std::result::Result<Self, String> {
        let args: Vec<_> = std::env::args().collect();
        let locale = language::Locale::new(language::user(&args))?;
        let arg = |key: &str| {
            args.iter()
                .position(|a| a == key)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        let preview = arg("--preview");
        // `--preview error` shows the Hydra-running error; `--preview error-<key>` any other.
        let preview_error = preview.as_deref().and_then(|p| {
            let key = p.strip_prefix("error")?;
            let key = key.strip_prefix('-').unwrap_or("hydra_running");
            Kind::ALL
                .into_iter()
                .find(|k| k.key() == key && *k != Kind::Cancelled)
        });
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let mut model = Model::default();
        // 84.3 MB of 136.0 MB, as in the design.
        let total = 136 * 1024 * 1024;
        if preview.as_deref() == Some("download") {
            model.start(false);
            model.event(Event::Progress(88_394_957, Some(total)));
        }
        if preview.as_deref() == Some("install") {
            model.start(false);
            model.event(Event::Progress(total, Some(total)));
            model.event(Event::Unpacking(128 * 1024 * 1024, 341 * 1024 * 1024));
        }
        if preview.as_deref() == Some("done") {
            model.start(false);
            model.event(Event::Installed(PathBuf::from(platform::APP_EXE)));
        }
        if let Some(kind) = preview_error {
            if kind == Kind::Interrupted {
                model.downloaded = 45 * 1024 * 1024;
                model.total = Some(100 * 1024 * 1024);
            }
            model.event(Event::Error(Failure::new(kind, sample_raw(kind))));
        }
        let cleanup_preview = preview_error.is_some_and(Kind::cleanup);
        let previous = if let Some(p) = preview.as_deref() {
            p == "checkbox" || p == "checked" || cleanup_preview
        } else {
            platform::data_dirs().is_ok_and(|dirs| !dirs.is_empty())
        };
        let now = Instant::now();
        Ok(Self {
            renderer: None,
            frame_failures: 0,
            progress: model.percentage(),
            active_step: if model.phase == Phase::Ready { 0. } else { 1. },
            hover_amount: [0.; 4],
            check_amount: if preview.as_deref() == Some("checked") || cleanup_preview {
                1.
            } else {
                0.
            },
            error_amount: if preview_error.is_some() { 1. } else { 0. },
            portal: 0.,
            // The portal opens with a rush, then settles.
            speed: Ramp {
                from: 3.,
                to: 1.,
                start: 0.,
                duration: 1.2,
            },
            content_key: content_key(&model),
            content_since: 0.,
            model,
            locale,
            previous,
            checked: preview.as_deref() == Some("checked") || cleanup_preview,
            start: now,
            hover: (-1., -1.),
            pressed: None,
            focus: None,
            layout: Layout::default(),
            tx,
            rx,
            stop,
            kept: platform::Cache::default(),
            software: args.iter().any(|a| a == "--software"),
            dpi: arg("--scale")
                .and_then(|s| s.parse::<f32>().ok())
                .map_or(0., |s| 96. * s.clamp(1., 4.)),
            last_tick: now,
            preview: preview.is_some(),
            fixed_time: arg("--time")
                .and_then(|s| s.parse().ok())
                .or(preview.as_ref().map(|_| 4.)),
            capture: arg("--capture").map(PathBuf::from),
            closing: false,
            updating: preview.is_none() && update::Mode::of(&args).is_some(),
        })
    }
    fn hit(&self, x: f32, y: f32) -> Option<usize> {
        if self
            .fixed_time
            .unwrap_or_else(|| self.start.elapsed().as_secs_f32())
            < INTRO
        {
            return None;
        }
        for (i, r) in [
            self.layout.minimize,
            self.layout.close,
            self.layout.checkbox,
            self.layout.install,
            self.layout.secondary,
        ]
        .iter()
        .enumerate()
        {
            if r.contains(x, y) {
                return Some(i);
            }
        }
        None
    }
    fn activate(&mut self, id: usize) -> u8 {
        match id {
            0 => return 1,
            1 => return 2,
            2 => self.checked = !self.checked,
            // 4 ("Install anyway") skips the cleanup that failed.
            INSTALL | 4 => {
                if id == 4 {
                    self.checked = false;
                }
                if self.preview {
                    return 0;
                }
                if self.model.phase == Phase::Done {
                    if self.model.open() {
                        if let Some(app) = self.model.app.clone() {
                            platform::open(self.tx.clone(), app);
                        }
                    }
                } else if self.model.phase == Phase::Ready {
                    let downloaded = self
                        .kept
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_some();
                    self.model.start(downloaded);
                    platform::install(
                        self.tx.clone(),
                        self.checked,
                        self.stop.clone(),
                        self.kept.clone(),
                    );
                }
            }
            _ => {}
        }
        0
    }
    /// Takes in what the worker reported. An update opens Hydra as soon as it
    /// is installed, once: when that fails, the done screen offers it again.
    fn receive(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            self.model.event(event);
        }
        if self.updating && self.model.phase == Phase::Done && !self.closing {
            self.updating = false;
            self.activate(INSTALL);
        }
    }
    /// Draws a frame. With `wait`, first waits up to that many ms for the swap chain;
    /// without, the caller already waited (the handle counts down on each wait).
    /// A failed frame drops the renderer, which the main loop then recreates.
    unsafe fn render(&mut self, hwnd: HWND, wait: Option<u32>) {
        let Some(ready) = self.renderer.as_ref().map(Renderer::frame_ready) else {
            return;
        };
        if wait.is_some_and(|ms| WaitForSingleObject(ready, ms) != WAIT_OBJECT_0) {
            return;
        }
        if let Err(e) = self.draw(hwnd) {
            self.renderer = None;
            self.frame_failed(e);
        }
    }
    fn frame_failed(&mut self, e: Error) {
        self.frame_failures += 1;
        if self.frame_failures <= LOGGED_FRAME_FAILURES {
            log::error(format_args!("Drawing the window failed: {e}"));
        }
    }
    unsafe fn draw(&mut self, hwnd: HWND) -> Result<()> {
        self.receive();
        let dt = self.last_tick.elapsed().as_secs_f32().min(0.1);
        self.last_tick = Instant::now();
        let elapsed = self
            .fixed_time
            .unwrap_or_else(|| self.start.elapsed().as_secs_f32());
        let key = content_key(&self.model);
        if key != self.content_key {
            self.content_key = key;
            self.content_since = elapsed;
        }
        // Streaks race while installing, calm down once done, jump to warp as
        // Hydra opens, and slow to a crawl on errors.
        let speed = if self.model.error.is_some() {
            0.45
        } else {
            match self.model.phase {
                Phase::Ready => 1.,
                Phase::Downloading | Phase::Installing => 2.2,
                Phase::Done => 0.8,
                Phase::Opening | Phase::Finished => 3.,
            }
        };
        // Hovering the portal eases the streaks down, as if to take a closer look.
        let hovered = (0.0..PORTAL_WIDTH).contains(&self.hover.0);
        let speed = speed * if hovered { 0.25 } else { 1. };
        self.speed.retarget(speed, elapsed);
        self.portal += dt * self.speed.value(elapsed);
        self.progress += (self.model.percentage() - self.progress) * (dt / 0.3).min(1.);
        let step_target = if self.model.phase == Phase::Ready {
            0.
        } else {
            1.
        };
        self.active_step += (step_target - self.active_step).clamp(-dt / 0.4, dt / 0.4);
        let hover_rects = [
            self.layout.install,
            self.layout.minimize,
            self.layout.close,
            self.layout.secondary,
        ];
        for (i, rect) in hover_rects.iter().enumerate() {
            let target = if rect.contains(self.hover.0, self.hover.1) {
                1.
            } else {
                0.
            };
            self.hover_amount[i] += (target - self.hover_amount[i]).clamp(-dt / 0.25, dt / 0.25);
        }
        let target = if self.checked { 1. } else { 0. };
        self.check_amount += (target - self.check_amount).clamp(-dt / 0.2, dt / 0.2);
        let target = if self.model.error.is_some() { 1. } else { 0. };
        self.error_amount += (target - self.error_amount).clamp(-dt / 0.25, dt / 0.25);
        if self.renderer.is_none() {
            self.renderer = Some(Renderer::new(hwnd, self.dpi, self.software)?);
        }
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let fixed = self.fixed_time;
        self.layout = renderer.draw(View {
            model: &self.model,
            strings: &self.locale.strings,
            locale: self.locale.name(),
            rtl: self.locale.rtl,
            previous: self.previous,
            elapsed,
            portal: fixed.unwrap_or(self.portal),
            content: if fixed.is_some() {
                1.
            } else {
                model::ease((elapsed - self.content_since) / 0.35)
            },
            focus: self.focus,
            progress: self.progress,
            active_step: model::ease(self.active_step),
            hover_amount: self.hover_amount.map(model::ease),
            check_amount: model::ease(self.check_amount),
            error_amount: model::ease(self.error_amount),
        })?;
        if let Some(path) = self.capture.take() {
            renderer.capture(&path)?;
            PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0))?;
        }
        renderer.present()?;
        Ok(())
    }
}
/// A timed change of the portal speed. Speeding up starts slowly and builds
/// momentum; slowing down glides to a stop.
struct Ramp {
    from: f32,
    to: f32,
    start: f32,
    duration: f32,
}
impl Ramp {
    fn value(&self, now: f32) -> f32 {
        let t = ((now - self.start) / self.duration).clamp(0., 1.);
        let k = if self.to > self.from {
            // Cubic ease in and out: the streaks gather speed, then settle.
            if t < 0.5 {
                4. * t * t * t
            } else {
                1. - (2. - 2. * t).powi(3) / 2.
            }
        } else {
            1. - (1. - t).powi(3)
        };
        self.from + (self.to - self.from) * k
    }
    /// Heads for a new speed from wherever the current curve is.
    fn retarget(&mut self, to: f32, now: f32) {
        if (to - self.to).abs() < 1e-4 {
            return;
        }
        let from = self.value(now);
        *self = Ramp {
            from,
            to,
            start: now,
            duration: if to > from { 1.8 } else { 0.7 },
        };
    }
}
/// Timer that keeps frames coming while the window is being dragged.
const MOVE_TIMER: usize = 2;
/// Changes whenever the text column switches to different content.
fn content_key(model: &Model) -> u8 {
    let phase = match model.phase {
        Phase::Ready => 0,
        Phase::Downloading => 1,
        Phase::Installing => 2,
        _ => 3,
    };
    phase * 2 + model.error.is_some() as u8
}
/// Representative raw messages for `--preview error-<kind>` captures.
fn sample_raw(kind: Kind) -> &'static str {
    match kind {
        Kind::HydraRunning => {
            r"In use by another process: C:\Users\Ana\AppData\Roaming\hydra-neo\hydra-db\LOCK"
        }
        Kind::CleanupFailed => "Access is denied. (0x80070005)",
        Kind::Offline => "The server name or address could not be resolved. (0x80072EE7)",
        Kind::Unreachable => "The operation timed out. (0x80072EE2)",
        Kind::ServerError => "Server returned HTTP 503",
        Kind::BadRelease => "No Hydra release for Windows x64 is available",
        Kind::VerifyFailed => "The download's SHA-512 does not match the release",
        Kind::Interrupted => "Incomplete installer download",
        Kind::DiskFull => "There is not enough space on the disk. (os error 112)",
        Kind::FileError => "Access is denied. (os error 5)",
        Kind::InstallFailed => {
            r"C:\Users\Ana\AppData\Local\Programs\Hydra Neo: Access is denied. (os error 5)"
        }
        Kind::LaunchFailed => {
            "Failed to open Hydra: The operation was canceled by the user. (0x800704C7)"
        }
        Kind::Unknown | Kind::Cancelled => {
            r"The system cannot find the path specified. (os error 3) while creating C:\Users\Ana\AppData\Local\Temp\HydraInstaller-download-{5B1D…}"
        }
    }
}
impl Drop for App {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.renderer = None;
        if let Some(kept) = self.kept.lock().unwrap_or_else(|e| e.into_inner()).take() {
            kept.discard();
        }
    }
}

// Destroy the HWND before its App can be dropped, including initialization errors.
struct OwnedWindow(HWND);
impl Drop for OwnedWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.0).as_bool() {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let cs = &*(l.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
    }
    if message == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    if message == WM_ERASEBKGND {
        return LRESULT(1);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<App>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, message, w, l);
    }
    let mut action = 0u8;
    // Do not retain a mutable borrow when invoking APIs that synchronously reenter this procedure.
    let handled = if let Ok(mut app) = (*ptr).try_borrow_mut() {
        match message {
            // Dragging runs Windows' modal move loop, which starves the main loop.
            // A fast timer keeps the animation drawing until the move ends.
            WM_ENTERSIZEMOVE => {
                SetTimer(hwnd, MOVE_TIMER, 10, None);
                true
            }
            WM_EXITSIZEMOVE => {
                let _ = KillTimer(hwnd, MOVE_TIMER);
                true
            }
            WM_TIMER if w.0 == MOVE_TIMER => {
                // Wait at most one refresh for the swap chain, as the main loop does.
                app.render(hwnd, Some(16));
                true
            }
            WM_TIMER => {
                app.receive();
                let busy = matches!(
                    app.model.phase,
                    Phase::Downloading | Phase::Installing | Phase::Opening
                );
                if app.model.phase == Phase::Finished || (app.closing && !busy) {
                    action = 2;
                }
                true
            }
            WM_CLOSE => {
                let busy = matches!(
                    app.model.phase,
                    Phase::Downloading | Phase::Installing | Phase::Opening
                );
                if busy && !app.preview {
                    // Hide until the worker returns; opening Hydra still completes.
                    app.closing = true;
                    if app.model.phase != Phase::Opening {
                        app.stop.store(true, Ordering::Relaxed);
                    }
                    action = 6;
                } else {
                    action = 2;
                }
                true
            }
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut paint);
                // The swap-chain wait in the main loop schedules drawing. Paint
                // messages only validate damage, so input cannot add extra frames.
                let _ = EndPaint(hwnd, &paint);
                true
            }
            WM_DPICHANGED => {
                app.dpi = (w.0 & 0xffff) as f32;
                app.renderer = None;
                action = 3;
                true
            }
            WM_MOUSEMOVE => {
                let (x, y) = (
                    (l.0 as u16 as i16) as f32 * 96. / app.dpi,
                    ((l.0 >> 16) as u16 as i16) as f32 * 96. / app.dpi,
                );
                app.hover = (x, y);
                let mut track = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    ..Default::default()
                };
                let _ = TrackMouseEvent(&mut track);
                true
            }
            0x02A3 => {
                app.hover = (-1., -1.);
                true
            }
            WM_LBUTTONDOWN => {
                let (x, y) = (
                    (l.0 as u16 as i16) as f32 * 96. / app.dpi,
                    ((l.0 >> 16) as u16 as i16) as f32 * 96. / app.dpi,
                );
                app.pressed = app.hit(x, y);
                app.focus = None;
                if app.pressed.is_none() {
                    action = 4;
                } else {
                    action = 5;
                }
                true
            }
            WM_LBUTTONUP => {
                let (x, y) = (
                    (l.0 as u16 as i16) as f32 * 96. / app.dpi,
                    ((l.0 >> 16) as u16 as i16) as f32 * 96. / app.dpi,
                );
                if let Some(id) = app.pressed.take() {
                    if app.hit(x, y) == Some(id) {
                        action = app.activate(id);
                    }
                }
                true
            }
            WM_KEYDOWN => {
                match w.0 as u16 {
                    9 => {
                        // minimize, close, checkbox, install, install anyway
                        let backwards = GetKeyState(VK_SHIFT.0 as i32) < 0;
                        let step = if backwards { 4 } else { 1 };
                        let ready = app.model.phase == Phase::Ready;
                        let available = |id: usize| match id {
                            2 => ready && app.previous,
                            3 => ready || app.model.phase == Phase::Done,
                            4 => {
                                ready && app.model.error.as_ref().is_some_and(|f| f.kind.cleanup())
                            }
                            _ => true,
                        };
                        let mut id = app
                            .focus
                            .map_or(if backwards { 4 } else { 0 }, |i| (i + step) % 5);
                        while !available(id) {
                            id = (id + step) % 5;
                        }
                        app.focus = Some(id);
                    }
                    13 | 32 => {
                        if let Some(id) = app.focus {
                            action = app.activate(id);
                        }
                    }
                    27 => app.focus = None,
                    _ => {}
                }
                true
            }
            _ => false,
        }
    } else {
        false
    };
    match action {
        1 => {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        2 => {
            if message == WM_CLOSE || message == WM_TIMER {
                let _ = DestroyWindow(hwnd);
            } else {
                let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        3 => {
            let rect = &*(l.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        4 => {
            let _ = ReleaseCapture();
            SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), l);
        }
        5 => {
            SetCapture(hwnd);
        }
        6 => {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        _ => {}
    }
    if message == WM_LBUTTONUP {
        let _ = ReleaseCapture();
    }
    if handled {
        LRESULT(0)
    } else {
        DefWindowProcW(hwnd, message, w, l)
    }
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    log::start(&args);
    // Windows' installed apps list runs the copy in Hydra Neo's folder this way.
    if args.iter().any(|a| a == "--uninstall") {
        match language::Locale::new(language::user(&args)) {
            Ok(locale) => uninstall::run(&args, &locale),
            Err(e) => log::error(format_args!("The uninstaller could not start: {e}")),
        }
        return;
    }
    if let Some(mode) = update::Mode::of(&args) {
        // Started in the Electron app's folder, which Hydra then removes.
        let _ = std::env::set_current_dir(std::env::temp_dir());
        if mode == update::Mode::Silent {
            std::process::exit(update::run_silent());
        }
    }
    if let Err(e) = unsafe { run() } {
        log::error(format_args!("The window failed: {e}"));
        let message = platform::wide(&e);
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(message.as_ptr()),
                w!("Hydra Installer"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}
unsafe fn run() -> std::result::Result<(), String> {
    CoInitializeEx(None, COINIT_APARTMENTTHREADED)
        .ok()
        .map_err(platform::err)?;
    let result = (|| -> std::result::Result<(), String> {
        let instance = GetModuleHandleW(None).map_err(platform::err)?;
        let class = w!("HydraNativeInstaller");
        // MAKEINTRESOURCEW(1): an integer resource identifier, never dereferenced.
        #[allow(clippy::manual_dangling_ptr)]
        let icon_id = PCWSTR(1usize as *const u16);
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(platform::err)?,
            hIcon: LoadIconW(instance, icon_id).unwrap_or_default(),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(Error::from_win32().to_string());
        }
        let app = Box::new(RefCell::new(App::new()?));
        // Open on the monitor the pointer is on: where the user started the
        // installer. Without a pointer position, that is the primary monitor.
        let mut pointer = POINT::default();
        let _ = GetCursorPos(&mut pointer);
        let monitor = MonitorFromPoint(pointer, MONITOR_DEFAULTTOPRIMARY);
        if app.borrow().dpi == 0. {
            let (mut dpi, mut dpi_y) = (0, 0);
            let known = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_ok();
            app.borrow_mut().dpi = if known && dpi > 0 {
                dpi as f32
            } else {
                GetDpiForSystem() as f32
            };
        }
        let scale = app.borrow().dpi / 96.;
        let (width, height) = (
            (WIDTH * scale).round() as i32,
            (HEIGHT * scale).round() as i32,
        );
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut work = RECT::default();
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            work = info.rcWork;
        } else {
            SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut work as *mut RECT).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .map_err(platform::err)?;
        }
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            class,
            w!("Hydra Installer"),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU,
            (work.left + work.right - width) / 2,
            (work.top + work.bottom - height) / 2,
            width,
            height,
            None,
            None,
            instance,
            Some((&*app as *const RefCell<App>).cast()),
        )
        .map_err(platform::err)?;
        let window = OwnedWindow(hwnd);
        {
            let mut a = app.borrow_mut();
            // Windows 11 rounds the borderless window like any other; older versions ignore this.
            let corners = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&corners as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
                std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
            );
            let renderer = Renderer::new(hwnd, a.dpi, a.software).map_err(platform::err)?;
            log::info(format_args!(
                "Drawing with {}, language {}",
                renderer.describe(),
                a.locale.name().display()
            ));
            a.renderer = Some(renderer);
            a.start = Instant::now();
            a.last_tick = a.start;
            // The user already asked for the update in the Electron app.
            if a.updating {
                a.activate(INSTALL);
            }
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        // Ask for the foreground once, so the window doesn't open behind the
        // browser or folder it was started from. Windows decides; nothing
        // forces it, and a `--capture` run leaves the focus where it was.
        if app.borrow().capture.is_none() {
            let _ = SetForegroundWindow(hwnd);
        }
        // Only poll worker completion here, including while minimized or closing.
        // Animation frames are paced by DXGI, not the coarse WM_TIMER clock.
        SetTimer(hwnd, 1, 100, None);
        let mut message = MSG::default();
        'running: loop {
            // Bound input processing so a busy queue cannot starve animation.
            for _ in 0..64 {
                if !PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    break;
                }
                if message.message == WM_QUIT {
                    break 'running;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let visible = !app.borrow().closing && !IsIconic(hwnd).as_bool();
            if visible && app.borrow().renderer.is_none() {
                let mut a = app.borrow_mut();
                match Renderer::new(hwnd, a.dpi, a.software) {
                    Ok(renderer) => a.renderer = Some(renderer),
                    Err(e) => a.frame_failed(e),
                }
            }
            let frame = if visible {
                app.borrow().renderer.as_ref().map(Renderer::frame_ready)
            } else {
                None
            };
            let handles: Vec<_> = frame.into_iter().collect();
            let ready =
                MsgWaitForMultipleObjectsEx(Some(&handles), 100, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            if ready == WAIT_FAILED {
                return Err(Error::from_win32().to_string());
            }
            if frame.is_some() && ready == WAIT_OBJECT_0 {
                app.borrow_mut().render(hwnd, None);
            }
        }
        drop(window);
        drop(app);
        log::info("Closed");
        Ok(())
    })();
    CoUninitialize();
    result
}

#[cfg(test)]
mod tests {
    use super::Ramp;
    #[test]
    fn speed_ramp_builds_momentum_and_glides() {
        let mut ramp = Ramp {
            from: 1.,
            to: 1.,
            start: 0.,
            duration: 1.,
        };
        ramp.retarget(3., 0.);
        assert!((ramp.value(0.) - 1.).abs() < 1e-4);
        // The first tenth of a speed-up covers far less than a tenth of the change.
        assert!(ramp.value(0.18) < 1.02);
        assert!((ramp.value(1.8) - 3.).abs() < 1e-4);
        // Retargeting mid-curve continues from the current speed.
        let mid = ramp.value(0.9);
        ramp.retarget(1., 0.9);
        assert!((ramp.value(0.9) - mid).abs() < 1e-4);
        // Slowing down moves fastest at first.
        assert!(ramp.value(0.9 + 0.07) < mid - 0.2 * (mid - 1.));
        assert!((ramp.value(2.) - 1.).abs() < 1e-4);
    }
}
