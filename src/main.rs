#![cfg_attr(
    all(windows, not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::fs;
use std::io::{BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const VID: u16 = 0x1b1c;
const PID: u16 = 0x0c39;
const CHUNK: usize = 1016;
const DEFAULT_FPS: f64 = 20.0;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Settings {
    video: Option<PathBuf>,
    orientation: u16,
    fps: f64,
    loop_playback: bool,
    autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            video: None,
            orientation: 0,
            fps: DEFAULT_FPS,
            loop_playback: true,
            autostart: true,
        }
    }
}

fn settings_path() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".config"))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("lcdcap")
}

fn load_settings() -> Settings {
    match fs::read(settings_path().join("settings.json")) {
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(s) => s,
            Err(e) => {
                log_line(&format!(
                    "settings parse err: {e} | raw={}",
                    String::from_utf8_lossy(&b)
                ));
                Settings::default()
            }
        },
        Err(_) => Settings::default(),
    }
}

fn save_settings(s: &Settings) {
    let dir = settings_path();
    let _ = fs::create_dir_all(&dir);
    if let Ok(json) = serde_json::to_vec_pretty(s) {
        let _ = fs::write(dir.join("settings.json"), json);
    }
}

fn transpose_filter(orientation: u16) -> &'static str {
    match orientation {
        90 => "transpose=1,",
        180 => "transpose=2,transpose=2,",
        270 => "transpose=2,",
        _ => "",
    }
}

fn send_frame(dev: &hidapi::HidDevice, jpeg: &[u8]) -> Result<(), String> {
    let total = jpeg.len().div_ceil(CHUNK);
    let mut report = [0u8; 1024];
    for (i, chunk) in jpeg.chunks(CHUNK).enumerate() {
        report[0] = 0x02; // report id
        report[1] = 0x05;
        report[2] = 0x03; // live framebuffer
        report[3] = if i + 1 == total { 1 } else { 0 };
        report[4..6].copy_from_slice(&(i as u16).to_le_bytes());
        report[6..8].copy_from_slice(&(chunk.len() as u16).to_le_bytes());
        report[8..8 + chunk.len()].copy_from_slice(chunk);
        dev.write(&report)
            .map_err(|e| format!("HID write failed: {e} — reseat the cap"))?;
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn play_session(
    video: &PathBuf,
    orientation: u16,
    fps: f64,
    stop: &AtomicBool,
    child_slot: &Arc<Mutex<Option<Child>>>,
) -> Result<(), String> {
    log_line(&format!("session start: {:?} ori={orientation} fps={fps}", video));
    let api = hidapi::HidApi::new().map_err(|e| format!("HidApi: {e}"))?;
    let dev = api
        .open(VID, PID)
        .map_err(|_| "LCD cap not found on USB".to_string())?;
    log_line("hid open");

    let vf = format!(
        "fps={fps},{transpose}crop='min(iw,ih)':'min(iw,ih)',scale=480:480",
        transpose = transpose_filter(orientation)
    );

    let interval = Duration::from_secs_f64(1.0 / fps);
    let mut total_frames: u64 = 0;

    // Prefer an ffmpeg bundled next to the exe; fall back to PATH.
    let ffmpeg = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            let local = exe.parent()?.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
            local.is_file().then(|| local.into_os_string())
        })
        .unwrap_or_else(|| "ffmpeg".into());

    loop {
        let mut cmd = Command::new(&ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-i")
            .arg(video)
            .arg("-vf")
            .arg(&vf)
            .args(["-f", "image2pipe", "-vcodec", "mjpeg", "-q:v", "6", "-an", "-sn", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let mut child = cmd.spawn().map_err(|e| format!("spawn ffmpeg: {e}"))?;
        log_line(&format!("ffmpeg spawned pid {}", child.id()));
        let stdout = child.stdout.take().expect("piped stdout");
        {
            let mut slot = child_slot.lock().unwrap();
            *slot = Some(child);
        }

        let mut reader = BufReader::new(stdout);
        let mut buf: Vec<u8> = Vec::with_capacity(128 * 1024);
        let mut tmp = [0u8; 64 * 1024];
        let t0 = Instant::now();
        let cycle_start_frames = total_frames;
        let mut n: u64 = 0;
        let mut eof = false;

        while !stop.load(Ordering::Relaxed) && !eof {
            // extract all complete frames currently buffered
            loop {
                let Some(start) = find_seq(&buf, 0xffd8) else {
                    buf.clear();
                    break;
                };
                match find_seq(&buf[start..], 0xffd9) {
                    Some(rel_end) => {
                        let end = start + rel_end + 2;
                        let jpeg = buf[start..end].to_vec();
                        buf.drain(..end);
                        n += 1;
                        total_frames += 1;
                        if total_frames == 1 {
                            log_line("first frame sent");
                        }
                        send_frame(&dev, &jpeg)?;
                        let target = t0 + interval.saturating_mul(n as u32);
                        if let Some(d) = target.checked_duration_since(Instant::now()) {
                            thread::sleep(d);
                        }
                    }
                    None => {
                        buf.drain(..start);
                        break;
                    }
                }
            }
            match reader.read(&mut tmp) {
                Ok(0) => eof = true,
                Ok(k) => buf.extend_from_slice(&tmp[..k]),
                Err(_) => eof = true,
            }
        }

        // terminate this cycle's ffmpeg
        let mut slot = child_slot.lock().unwrap();
        if let Some(mut c) = slot.take() {
            let _ = c.kill();
            let _ = c.wait();
        }

        if stop.load(Ordering::Relaxed) || !eof {
            return Ok(()); // stopped by user
        }
        if total_frames == cycle_start_frames {
            return Err("ffmpeg produced no frames — bad file, or ffmpeg missing next to lcdcap and on PATH".into());
        }
        if !loop_requested.load(Ordering::Relaxed) {
            return Ok(());
        }
    }
}

fn report_error(e: String) {
    log_line(&e);
    std::thread::spawn(move || {
        let _ = rfd::MessageDialog::new()
            .set_title("lcdcap")
            .set_description(e)
            .set_level(rfd::MessageLevel::Warning)
            .show();
    });
}

fn log_line(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(settings_path().join("log.txt"))
    {
        let _ = writeln!(f, "{} {msg}", chrono_like_time());
    }
}

fn chrono_like_time() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("[{secs}]")
}

static loop_requested: AtomicBool = AtomicBool::new(true);

fn find_seq(hay: &[u8], marker: u16) -> Option<usize> {
    let hi = (marker >> 8) as u8;
    let lo = (marker & 0xff) as u8;
    hay.windows(2).position(|w| w[0] == hi && w[1] == lo)
}

enum UserMsg {
    Menu(MenuEvent),
    Tray(TrayIconEvent),
    Notify(String),
}

struct AppState {
    settings: Settings,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl AppState {
    fn stop_playback(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    fn play(&mut self, tray: &TrayIcon) {
        self.stop_playback();
        self.stop.store(false, Ordering::Relaxed);
        let Some(video) = self.settings.video.clone() else {
            return;
        };
        let orientation = self.settings.orientation;
        let fps = self.settings.fps;
        loop_requested.store(self.settings.loop_playback, Ordering::Relaxed);

        let stop = self.stop.clone();
        let child = self.child.clone();

        self.handle = Some(
            thread::Builder::new()
                .name("playback".into())
                .spawn(move || {
                    if let Err(e) = play_session(&video, orientation, fps, &stop, &child) {
                        report_error(e);
                    }
                })
                .expect("spawn playback thread"),
        );
        let _ = tray;
    }
}

/// Sleeps on Windows default to ~1.5 ms granularity; the per-chunk 1 ms
/// pacing in send_frame burns CPU without it.
#[cfg(windows)]
fn bump_timer_resolution() {
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
    }
    unsafe { timeBeginPeriod(1); }
}

#[cfg(not(windows))]
fn bump_timer_resolution() {}

#[cfg(windows)]
fn set_autostart(enabled: bool) {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let Ok(exe) = std::env::current_exe() else { return };
    if let Ok(hkcu) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
    {
        let (key, _) = hkcu;
        if enabled {
            if key.get_value::<String, _>("lcdcap").ok().as_deref()
                != Some(&exe.to_string_lossy().to_string())
            {
                let _ = key.set_value("lcdcap", &exe.to_string_lossy().to_string());
            }
        } else {
            let _ = key.delete_value("lcdcap");
        }
    }
}

#[cfg(not(windows))]
fn set_autostart(enabled: bool) {
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(home) = std::env::var_os("HOME") else { return };
    let dir = PathBuf::from(home).join(".config/autostart");
    let file = dir.join("lcdcap.desktop");
    if enabled {
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(
            file,
            format!(
                "[Desktop Entry]\nType=Application\nName=lcdcap\nExec={}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
                exe.display()
            ),
        );
    } else {
        let _ = fs::remove_file(file);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    bump_timer_resolution();
    log_line("main: start");

    let event_loop = EventLoopBuilder::<UserMsg>::with_user_event().build();
    log_line("main: event loop built");
    // No helper window: tray-icon creates its own hidden message window, and
    // an extra always-invisible tao window caused a WM_PAINT wake-up storm
    // (~60% CPU) on Windows.
    // hidden helper window: keeps the message pump alive for tray events
    // (tao on Windows pumps messages only when at least one window exists)

    let icon_bytes = include_bytes!("lcdcap.ico");
    let img = image::load_from_memory(icon_bytes)?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    let icon = Icon::from_rgba(img.into_raw(), w, h)?;

    let mut settings = load_settings();
    let arg_video = std::env::args().nth(1).map(PathBuf::from).filter(|p| p.is_file());
    if arg_video.is_some() {
        settings.video = arg_video;
        save_settings(&settings);
    }
    set_autostart(settings.autostart);

    let menu = Menu::new();
    let play_item = MenuItem::with_id("play", "Play video…", true, None);
    let stop_item = MenuItem::with_id("stop", "Stop", true, None);
    let sep1 = PredefinedMenuItem::separator();
    let ori_submenu = Submenu::new("Orientation", true);
    let ori0 = CheckMenuItem::with_id("ori0", "0°", true, false, None);
    let ori90 = CheckMenuItem::with_id("ori90", "90°", true, false, None);
    let ori180 = CheckMenuItem::with_id("ori180", "180°", true, false, None);
    let ori270 = CheckMenuItem::with_id("ori270", "270°", true, false, None);
    for it in [&ori0, &ori90, &ori180, &ori270] {
        ori_submenu.append(it)?;
    }
    let loop_item = CheckMenuItem::with_id("loop", "Loop", true, settings.loop_playback, None);
    let autostart_label = if cfg!(windows) { "Start with Windows" } else { "Start at login" };
    let autostart_item =
        CheckMenuItem::with_id("autostart", autostart_label, true, settings.autostart, None);
    let sep2 = PredefinedMenuItem::separator();
    let quit_item = MenuItem::with_id("quit", "Quit lcdcap", true, None);
    menu.append(&play_item)?;
    menu.append(&stop_item)?;
    menu.append(&sep1)?;
    menu.append(&ori_submenu)?;
    menu.append(&loop_item)?;
    menu.append(&autostart_item)?;
    menu.append(&sep2)?;
    menu.append(&quit_item)?;

    let mut state = AppState {
        settings,
        stop: Arc::new(AtomicBool::new(false)),
        child: Arc::new(Mutex::new(None)),
        handle: None,
    };

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon.clone())
        .with_tooltip("lcdcap — Corsair LCD Cap video")
        .build()?;
    log_line("main: tray built");

    fn sync_ui(state: &AppState, ori: [&CheckMenuItem; 4], loop_item: &CheckMenuItem) {
        for (i, it) in ori.iter().enumerate() {
            let _ = it.set_checked(state.settings.orientation == (i * 90) as u16);
        }
        let _ = loop_item.set_checked(state.settings.loop_playback);
    }
    sync_ui(
        &state,
        [&ori0, &ori90, &ori180, &ori270],
        &loop_item,
    );

    if let Some(v) = &state.settings.video.clone() {
        log_line(&format!("main: autoplay {:?}", v));
        if v.is_file() {
            state.play(&tray);
        }
    } else {
        log_line("main: no video in settings");
    }

    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new({
        let p = proxy.clone();
        move |me: MenuEvent| {
            let _ = p.send_event(UserMsg::Menu(me));
        }
    })));
    TrayIconEvent::set_event_handler(Some({
        let p = proxy.clone();
        move |ev: TrayIconEvent| {
            let _ = p.send_event(UserMsg::Tray(ev));
        }
    }));

    let proxy2 = proxy.clone();
    let mut open_picker = move |state: &mut AppState, tray: &TrayIcon| {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter(
                "Video",
                &["mp4", "mkv", "webm", "mov", "avi", "m4v", "mpg", "flv", "ts", "gif"],
            )
            .add_filter("All files", &["*"])
            .pick_file()
        {
            state.settings.video = Some(path);
            save_settings(&state.settings);
            state.play(tray);
        }
        let _ = proxy2;
    };

    event_loop.run(move |event, _target, control_flow| {
        match event {
            Event::UserEvent(UserMsg::Menu(me)) => {
                match me.id().0.as_str() {
                    "play" => open_picker(&mut state, &tray),
                    "stop" => state.stop_playback(),
                    "loop" => {
                        state.settings.loop_playback = loop_item.is_checked();
                        loop_requested.store(state.settings.loop_playback, Ordering::Relaxed);
                        save_settings(&state.settings);
                    }
                    "autostart" => {
                        state.settings.autostart = autostart_item.is_checked();
                        set_autostart(state.settings.autostart);
                        save_settings(&state.settings);
                    }
                    "quit" => {
                        state.stop_playback();
                        *control_flow = ControlFlow::Exit;
                    }
                    id if id.starts_with("ori") => {
                        let deg: u16 = id[3..].parse().unwrap_or(0);
                        if deg != state.settings.orientation {
                            state.settings.orientation = deg;
                            save_settings(&state.settings);
                            sync_ui(&state, [&ori0, &ori90, &ori180, &ori270], &loop_item);
                            state.play(&tray);
                        }
                    }
                    _ => {}
                }
            }
            Event::UserEvent(UserMsg::Tray(ev)) => {
                if let TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                } = ev
                {
                    open_picker(&mut state, &tray);
                }
            }
            Event::UserEvent(UserMsg::Notify(_)) => {}
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            _ => {}
        }
        if *control_flow != ControlFlow::Exit {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(100));
        }
    });

    Ok(())
}
