//! AirPlay receiver for Windows: shows an iPhone, iPad or Mac over Wi-Fi, and any
//! webcam or HDMI capture card over USB. See `docs/design.md`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod camera;
mod firewall;
mod identity;
mod nal;
mod paint;
mod replay;
mod stage;
mod state;
mod ui;
mod video;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use shairplay::{
    AudioCodec, AudioFormat, AudioHandler, AudioSession, PacketKind, RaopServer, VideoHandler,
    VideoPacket, VideoSession,
};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use audio::{Gain, MirrorAudio};
use firewall::Reach;
use stage::{Links, Stage};
use state::{Event, Key};

const CLASS: PCWSTR = w!("airplay-receiver");
const PORT: u16 = 7000;
/// Requests from the picture thread to the window.
pub const APP_FULL_SCREEN: u32 = WM_APP + 1;
pub const APP_CURSOR: u32 = WM_APP + 2;

/// Client size of the window: width in the high half, height in the low half.
static WINDOW_SIZE: AtomicU64 = AtomicU64::new(0);
static CURSOR_VISIBLE: AtomicBool = AtomicBool::new(true);
static STAGE: OnceLock<Stage> = OnceLock::new();

fn post(event: Event) {
    if let Some(stage) = STAGE.get() {
        stage.post(event);
    }
}

/// Receives what the AirPlay library has to say.
struct Mirror {
    stage: Stage,
    gain: Arc<Gain>,
    connections: AtomicUsize,
    streams: AtomicU64,
}

impl VideoHandler for Mirror {
    fn video_init(&self) -> Box<dyn VideoSession> {
        tracing::info!("Picture stream opened");
        let id = self.streams.fetch_add(1, Ordering::Relaxed) + 1;
        Box::new(Stream { id, stage: self.stage.clone() })
    }
}

struct Stream {
    id: u64,
    stage: Stage,
}

impl VideoSession for Stream {
    fn on_video(&mut self, packet: VideoPacket) {
        if matches!(packet.kind, PacketKind::AvcC | PacketKind::HvcC | PacketKind::Payload) {
            tokio::task::block_in_place(|| self.stage.packet(self.id, packet));
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        tracing::info!("Picture stream closed");
        self.stage.post(Event::MirrorEnded(self.id));
    }
}

/// Music sent on its own, without mirroring.
struct Music {
    player: MirrorAudio,
    stage: Stage,
}

impl AudioSession for Music {
    fn audio_process(&mut self, samples: &[f32]) {
        self.player.audio_process(samples);
    }
    fn audio_flush(&mut self) {
        self.player.audio_flush();
    }
}

impl Drop for Music {
    fn drop(&mut self) {
        self.stage.post(Event::MusicOnly(false));
    }
}

impl AudioHandler for Mirror {
    fn audio_init(&self, format: AudioFormat) -> Box<dyn AudioSession> {
        tracing::info!(?format, "Sound stream opened");
        let mirrored = format.codec == AudioCodec::AacEld;
        let player = MirrorAudio::new(format.sample_rate, self.gain.clone(), mirrored);
        if mirrored {
            return Box::new(player);
        }
        self.stage.post(Event::MusicOnly(true));
        Box::new(Music { player, stage: self.stage.clone() })
    }
    fn on_volume(&self, volume: f32) {
        self.gain.set_db(volume);
    }
    fn on_sender(&self, model: &str) {
        self.stage.post(Event::Sender(ui::device_name(model)));
    }
    fn on_client_connected(&self, _addr: &str) {
        let n = self.connections.fetch_add(1, Ordering::Relaxed) + 1;
        self.stage.post(Event::Connections(n));
    }
    fn on_client_disconnected(&self, _addr: &str) {
        let n = self.connections.fetch_sub(1, Ordering::Relaxed) - 1;
        self.stage.post(Event::Connections(n));
    }
}

/// Where the app keeps a file: the user's own app data folder, or beside the program if a copy
/// already keeps its identity there.
pub fn data_file(name: &str) -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    if exe.with_file_name(identity::FILE).is_file() {
        return Ok(exe.with_file_name(name));
    }
    let base = std::env::var_os("LOCALAPPDATA").ok_or(std::io::ErrorKind::NotFound)?;
    let dir = std::path::PathBuf::from(base).join("AirPlayReceiver");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(name))
}

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--firewall") {
        std::process::exit(firewall::set_rule(args.next().as_deref() == Some("add")));
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env();
    // Opened normally there is no console, so the log goes to a file.
    let file = data_file("airplay-receiver.log").ok().filter(|_| filter.is_err());
    let file = file.and_then(|f| std::fs::File::create(f).ok());
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter.unwrap_or_else(|_| "info,symphonia=warn,mdns_sd=warn".into()))
        .with_ansi(false);
    match file {
        Some(f) => log.with_writer(std::sync::Mutex::new(f)).init(),
        None => log.init(),
    }
    if let Err(e) = run() {
        fail(&e.to_string());
    }
}

/// Without a window there is nowhere else to say it.
fn fail(why: &str) -> ! {
    tracing::error!("{why}");
    let text = HSTRING::from(format!("The AirPlay receiver has to close.\n\n{why}"));
    // SAFETY: both strings outlive the call.
    unsafe { MessageBoxW(None, &text, w!("AirPlay receiver"), MB_OK | MB_ICONERROR) };
    std::process::exit(1);
}

/// Brings the window of a copy that is already running to the front.
fn already_running() -> bool {
    // SAFETY: the mutex handle is kept on purpose until the program ends.
    unsafe {
        let _ = CreateMutexW(None, false, w!("Local\\airplay-receiver"));
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return false;
        }
        if let Ok(window) = FindWindowW(CLASS, None) {
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            }
            let _ = SetForegroundWindow(window);
        }
        true
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let replay = args.get(1).is_some_and(|a| a == "--replay").then(|| args.get(2)).flatten();
    if replay.is_none() && already_running() {
        return Ok(());
    }
    let window = open_window()?;
    let (stage, inbox) = Stage::new();
    let _ = STAGE.set(stage.clone());
    let airplay = Arc::new(Gain::new());
    let disconnector = Arc::new(OnceLock::new());
    let links = Links {
        window: window.0 as usize,
        stage: stage.clone(),
        airplay: airplay.clone(),
        disconnector: disconnector.clone(),
    };
    std::thread::Builder::new().name("picture".into()).spawn(move || {
        if let Err(e) = stage::run(&inbox, &links) {
            fail(&e.to_string());
        }
    })?;
    camera::list(&stage);

    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let mut server = None;
    if let Some(file) = replay {
        replay::start(file, stage)?;
    } else {
        let mirror = Arc::new(Mirror {
            stage: stage.clone(),
            gain: airplay,
            connections: AtomicUsize::new(0),
            streams: AtomicU64::new(0),
        });
        let store = identity::Store::open()?;
        let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
        let mut s = RaopServer::builder()
            .name(&name)
            .hwaddr(store.hwaddr.to_vec())
            .pairing_store(Arc::new(store))
            .port(PORT)
            .video_handler(mirror.clone())
            .build(mirror)?;
        match runtime.block_on(s.start()) {
            Ok(()) => {
                tracing::info!("Ready: choose \"{name}\" in Screen Mirroring");
                let _ = disconnector.set(s.disconnector());
                std::thread::spawn(move || watch_network(&stage, PORT));
                server = Some(s);
            }
            // USB viewing still works.
            Err(e) => {
                tracing::error!("AirPlay: {e}");
                stage.post(Event::Problem(Some("AirPlay could not start. Another app may be using it.".into())));
            }
        }
    }

    let mut msg = MSG::default();
    // SAFETY: ordinary message loop on the thread that made the window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if let Some(mut s) = server {
        // Says goodbye on the network so the name disappears from the iPhone at once.
        let _ = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(1), s.stop()).await });
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Keeps the standby screen's message true: often while something is wrong.
fn watch_network(stage: &Stage, port: u16) {
    let mut shown = None;
    loop {
        let problem = match firewall::reach(port) {
            Ok(Reach::Open) => None,
            Ok(Reach::Blocked) => Some("Not visible on the network. Allow this app in Windows Firewall."),
            Ok(Reach::NoNetwork) => Some("Not connected to a network."),
            // Better silent than wrong.
            Err(e) => {
                tracing::warn!("Firewall check: {e}");
                None
            }
        };
        if problem != shown {
            shown = problem;
            stage.post(Event::Problem(problem.map(Into::into)));
        }
        std::thread::sleep(Duration::from_secs(if problem.is_some() { 5 } else { 60 }));
    }
}

// --- Window ---

pub fn window_size() -> (u32, u32) {
    let v = WINDOW_SIZE.load(Ordering::Relaxed);
    ((v >> 32) as u32, v as u32)
}

fn open_window() -> windows::core::Result<HWND> {
    // SAFETY: class and window are created on the thread that runs the message loop.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(on_message),
            hInstance: instance,
            lpszClassName: CLASS,
            hIcon: icon()?,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let dpi = GetDpiForSystem();
        let mut r = RECT { left: 0, top: 0, right: (1280 * dpi / 96) as i32, bottom: (720 * dpi / 96) as i32 };
        let _ = AdjustWindowRectExForDpi(&mut r, WS_OVERLAPPEDWINDOW, false, WS_EX_NOREDIRECTIONBITMAP, dpi);
        let window = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            CLASS,
            w!("AirPlay receiver"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            r.right - r.left,
            r.bottom - r.top,
            None,
            None,
            Some(instance),
            None,
        )?;
        // The title bar takes the ground colour (Windows 11; ignored elsewhere).
        let (dark, ground) = (1u32, COLORREF(paint::GROUND));
        let _ = DwmSetWindowAttribute(window, DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const dark).cast(), 4);
        let _ = DwmSetWindowAttribute(window, DWMWA_CAPTION_COLOR, (&raw const ground).cast(), 4);
        let _ = ShowWindow(window, SW_SHOW);
        Ok(window)
    }
}

/// A white screen outline on the ground colour.
fn icon() -> windows::core::Result<HICON> {
    const N: usize = 64;
    let mut pixels = vec![0u32; N * N];
    for (i, p) in pixels.iter_mut().enumerate() {
        let (x, y) = ((i % N) as f32 + 0.5, (i / N) as f32 + 0.5);
        let c = N as f32 / 2.0;
        // Coverage of a shape at this pixel, from its signed distance.
        let cover = |d: f32| (0.5 - d).clamp(0.0, 1.0);
        let (qx, qy) = (((x - c).abs() - c + 14.0).max(0.0), ((y - c).abs() - c + 14.0).max(0.0));
        let square = cover(qx.hypot(qy) - 14.0);
        let edge = ((x - c).abs() - 19.0).max((y - c).abs() - 13.0);
        let line = cover(edge.abs() - 2.5);
        let mix = |shift: u32| {
            let (a, b) = ((paint::GROUND >> shift & 0xff) as f32, (paint::FOREGROUND >> shift & 0xff) as f32);
            ((a + (b - a) * line) as u32) << shift
        };
        *p = ((square * 255.0) as u32) << 24 | mix(16) | mix(8) | mix(0);
    }
    // SAFETY: the bitmaps hold N x N pixels, which `pixels` and `mask` provide.
    unsafe {
        let color = CreateBitmap(N as i32, N as i32, 1, 32, Some(pixels.as_ptr().cast()));
        let mask = CreateBitmap(N as i32, N as i32, 1, 1, Some([0u8; N * N / 8].as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO { fIcon: true.into(), hbmColor: color, hbmMask: mask, ..Default::default() });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

fn key(code: usize, shift: bool) -> Option<Key> {
    Some(match VIRTUAL_KEY(code as u16) {
        VK_F11 => Key::FullScreen,
        VK_M => Key::Mute,
        VK_ESCAPE => Key::Escape,
        VK_TAB if shift => Key::Previous,
        VK_TAB => Key::Next,
        VK_UP => Key::Up,
        VK_DOWN => Key::Down,
        VK_RETURN | VK_SPACE => Key::Activate,
        _ => return None,
    })
}

extern "system" fn on_message(window: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let point = || (lp.0 as i16 as f32, (lp.0 >> 16) as i16 as f32);
    // SAFETY: called by Windows with a valid window; the pointers in `lp` are those
    // documented for each message.
    unsafe {
        match msg {
            WM_SIZE => {
                let (w, h) = (lp.0 as u32 & 0xffff, lp.0 as u32 >> 16);
                if w > 0 && h > 0 {
                    WINDOW_SIZE.store((w as u64) << 32 | h as u64, Ordering::Relaxed);
                    post(Event::Resized);
                }
            }
            WM_GETMINMAXINFO => {
                let dpi = GetDpiForWindow(window).max(96) as i32;
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT { x: 480 * dpi / 96, y: 320 * dpi / 96 };
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(window, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                post(Event::Resized);
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
                let (x, y) = point();
                post(Event::MouseMoved(x, y));
            }
            WM_MOUSELEAVE => post(Event::MouseLeft),
            WM_LBUTTONDOWN => {
                let (x, y) = point();
                post(Event::MouseDown(x, y));
            }
            WM_LBUTTONUP => {
                let (x, y) = point();
                post(Event::MouseUp(x, y));
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = point();
                post(Event::DoubleClick(x, y));
            }
            WM_KEYDOWN => {
                let held = lp.0 >> 30 & 1 != 0;
                match key(wp.0, GetKeyState(VK_SHIFT.0 as i32) < 0) {
                    // Holding a key moves through lists but does not switch things on and off.
                    Some(k) if !held || matches!(k, Key::Next | Key::Previous | Key::Up | Key::Down) => post(Event::Key(k)),
                    _ => {}
                }
            }
            WM_SETCURSOR if lp.0 as u32 & 0xffff == HTCLIENT && !CURSOR_VISIBLE.load(Ordering::Relaxed) => {
                SetCursor(None);
                return LRESULT(1);
            }
            APP_CURSOR => {
                CURSOR_VISIBLE.store(wp.0 != 0, Ordering::Relaxed);
                SetCursor(if wp.0 != 0 { LoadCursorW(None, IDC_ARROW).ok() } else { None });
            }
            APP_FULL_SCREEN => {
                toggle_full_screen(window);
                post(Event::FullScreen(is_full_screen(window)));
            }
            // A camera was plugged in or removed.
            WM_DEVICECHANGE if wp.0 == DBT_DEVNODES_CHANGED as usize => {
                if let Some(stage) = STAGE.get() {
                    camera::list(stage);
                }
                return LRESULT(1);
            }
            // The clock may have jumped.
            WM_TIMECHANGE | WM_POWERBROADCAST => {
                post(Event::Resized);
                return LRESULT(1);
            }
            WM_DESTROY => PostQuitMessage(0),
            _ => return DefWindowProcW(window, msg, wp, lp),
        }
    }
    LRESULT(0)
}

fn is_full_screen(window: HWND) -> bool {
    // SAFETY: reads a window property.
    unsafe { GetWindowLongPtrW(window, GWL_STYLE) as u32 & WS_CAPTION.0 == 0 }
}

fn toggle_full_screen(window: HWND) {
    static BEFORE: std::sync::Mutex<Option<WINDOWPLACEMENT>> = std::sync::Mutex::new(None);
    let full = is_full_screen(window);
    // SAFETY: window calls on the window's own thread. The lock is not held while
    // Windows sends messages back into `on_message`.
    unsafe {
        if full {
            SetWindowLongPtrW(window, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize);
            let before = BEFORE.lock().unwrap().take();
            if let Some(p) = before {
                let _ = SetWindowPlacement(window, &p);
            }
            let _ = SetWindowPos(window, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        } else {
            let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let _ = GetWindowPlacement(window, &mut p);
            *BEFORE.lock().unwrap() = Some(p);
            let mut m = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST), &mut m);
            let r = m.rcMonitor;
            SetWindowLongPtrW(window, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
            let _ = SetWindowPos(window, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_FRAMECHANGED);
        }
    }
}

