//! Real screen capture (xcap) and input (enigo).

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Keyboard, Mouse, Settings};
use freedive_core::action::{Key as FKey, Modifier, MouseButton, NamedKey};
use freedive_core::engine::{Captured, ScreenSource};
use freedive_core::frame::{MonitorInfo, Rect};
use freedive_core::input::{InputOp, InputSink};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ScreenOptions {
    /// Index into the monitor list. None picks the primary monitor.
    pub monitor: Option<usize>,
    /// Ask the OS for frames at logical size (macOS downscales in the compositor).
    /// Linux screenshots come at full size and the encoder scales them instead.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub logical: bool,
    pub fps: u32,
    /// App names whose windows get blacked out.
    pub mask_apps: Vec<String>,
}

pub fn monitor_list() -> Result<Vec<(String, MonitorInfo, bool)>, String> {
    let mons = xcap::Monitor::all().map_err(|e| e.to_string())?;
    mons.iter()
        .map(|m| {
            Ok((
                m.name().unwrap_or_default(),
                info(m)?,
                m.is_primary().unwrap_or(false),
            ))
        })
        .collect()
}

fn info(m: &xcap::Monitor) -> Result<MonitorInfo, String> {
    let e = |e: xcap::XCapError| e.to_string();
    Ok(MonitorInfo {
        x: m.x().map_err(e)?,
        y: m.y().map_err(e)?,
        width: m.width().map_err(e)?,
        height: m.height().map_err(e)?,
        scale: m.scale_factor().map_err(e)?,
    })
}

fn pick(index: Option<usize>) -> Result<xcap::Monitor, String> {
    let mut mons = xcap::Monitor::all().map_err(|e| e.to_string())?;
    if mons.is_empty() {
        return Err("no monitors found".into());
    }
    let i = match index {
        Some(i) if i < mons.len() => i,
        Some(i) => return Err(format!("monitor {i} does not exist, found {}", mons.len())),
        None => mons
            .iter()
            .position(|m| m.is_primary().unwrap_or(false))
            .unwrap_or(0),
    };
    Ok(mons.swap_remove(i))
}

/// Frames come from a feeder thread that owns the platform objects. On macOS
/// and Windows it is a push based video stream (ScreenCaptureKit, DXGI) that
/// only delivers when the screen changes. Elsewhere it polls.
pub struct NativeScreen {
    monitor: MonitorInfo,
    frames: Receiver<Result<Captured, String>>,
    last: Option<(u32, u32, Arc<Vec<u8>>)>,
    mask_apps: Vec<String>,
    stop: Arc<AtomicBool>,
}

impl NativeScreen {
    pub fn open(opts: ScreenOptions) -> Result<Self, String> {
        let (tx, rx) = sync_channel(1);
        let (ready_tx, ready_rx) = sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        {
            let stop = stop.clone();
            let opts = opts.clone();
            thread::Builder::new()
                .name("screen-feed".into())
                .spawn(move || feed(opts, tx, ready_tx, stop))
                .map_err(|e| e.to_string())?;
        }
        let monitor = ready_rx
            .recv()
            .map_err(|_| "capture thread exited".to_string())??;
        Ok(Self {
            monitor,
            frames: rx,
            last: None,
            mask_apps: opts.mask_apps.iter().map(|a| a.to_lowercase()).collect(),
            stop,
        })
    }
}

impl Drop for NativeScreen {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl ScreenSource for NativeScreen {
    fn monitor(&self) -> MonitorInfo {
        self.monitor
    }

    fn self_paced(&self) -> bool {
        true
    }

    fn grab(&mut self) -> Result<Captured, String> {
        // A static screen produces no frames, but the pacer still needs ticks,
        // so hand back the previous buffer when nothing arrives in time.
        let wait = if self.last.is_some() {
            Duration::from_millis(50)
        } else {
            Duration::from_secs(5)
        };
        match self.frames.recv_timeout(wait) {
            Ok(Ok(c)) => {
                self.last = Some((c.width, c.height, c.pixels.clone()));
                Ok(c)
            }
            Ok(Err(e)) => Err(e),
            Err(RecvTimeoutError::Timeout) => match &self.last {
                Some((w, h, p)) => Ok(Captured {
                    width: *w,
                    height: *h,
                    pixels: p.clone(),
                }),
                None => Err("no frame from the OS yet (screen recording permission?)".into()),
            },
            Err(RecvTimeoutError::Disconnected) => Err("capture stream ended".into()),
        }
    }

    fn private_rects(&mut self) -> Vec<Rect> {
        if self.mask_apps.is_empty() {
            return Vec::new();
        }
        let Ok(windows) = xcap::Window::all() else {
            return Vec::new();
        };
        windows
            .iter()
            .filter(|w| !w.is_minimized().unwrap_or(false))
            .filter(|w| {
                let app = w.app_name().unwrap_or_default().to_lowercase();
                self.mask_apps.iter().any(|m| app.contains(m.as_str()))
            })
            .filter_map(|w| {
                Some(Rect::new(
                    w.x().ok()?,
                    w.y().ok()?,
                    w.width().ok()?,
                    w.height().ok()?,
                ))
            })
            .collect()
    }
}

type FrameTx = SyncSender<Result<Captured, String>>;
type ReadyTx = SyncSender<Result<MonitorInfo, String>>;

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn feed(opts: ScreenOptions, tx: FrameTx, ready: ReadyTx, stop: Arc<AtomicBool>) {
    use xcap::{OutputSize, VideoRecorderOptions};

    let setup = || -> Result<_, String> {
        let monitor = pick(opts.monitor)?;
        let info = info(&monitor)?;
        let size = if opts.logical {
            OutputSize::Logical
        } else {
            OutputSize::Native
        };
        let rec_opts = VideoRecorderOptions::default()
            .fps(opts.fps)
            .output_size(size)
            .captures_cursor(false)
            .channel_capacity(1);
        let (recorder, frames) = monitor
            .video_recorder_with_options(rec_opts)
            .map_err(|e| e.to_string())?;
        recorder.start().map_err(|e| e.to_string())?;
        Ok((info, recorder, frames))
    };

    let (info, recorder, frames) = match setup() {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(info));

    while !stop.load(Ordering::Acquire) {
        match frames.recv_timeout(Duration::from_millis(250)) {
            Ok(f) => {
                if f.hdr.is_some() || f.raw.is_empty() {
                    continue;
                }
                let c = Captured {
                    width: f.width,
                    height: f.height,
                    pixels: Arc::new(f.raw),
                };
                if tx.send(Ok(c)).is_err() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = tx.send(Err("screen recorder stopped".into()));
                break;
            }
        }
    }
    let _ = recorder.stop();
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn feed(opts: ScreenOptions, tx: FrameTx, ready: ReadyTx, stop: Arc<AtomicBool>) {
    let monitor = match pick(opts.monitor).and_then(|m| Ok((info(&m)?, m))) {
        Ok((i, m)) => {
            let _ = ready.send(Ok(i));
            m
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let interval = Duration::from_secs_f64(1.0 / opts.fps.max(1) as f64);
    while !stop.load(Ordering::Acquire) {
        let t = std::time::Instant::now();
        let shot = monitor
            .capture_image()
            .map(|img| {
                let (width, height) = img.dimensions();
                Captured {
                    width,
                    height,
                    pixels: Arc::new(img.into_raw()),
                }
            })
            .map_err(|e| e.to_string());
        if tx.send(shot).is_err() {
            break;
        }
        if let Some(rest) = interval.checked_sub(t.elapsed()) {
            thread::sleep(rest);
        }
    }
}

pub struct NativeInput {
    enigo: Enigo,
}

impl NativeInput {
    pub fn open() -> Result<Self, String> {
        let settings = Settings {
            release_keys_when_dropped: true,
            ..Default::default()
        };
        let enigo = Enigo::new(&settings).map_err(|e| e.to_string())?;
        Ok(Self { enigo })
    }
}

fn button(b: MouseButton) -> Button {
    match b {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
    }
}

fn modifier(m: Modifier) -> enigo::Key {
    match m {
        #[cfg(target_os = "macos")]
        Modifier::Cmd => enigo::Key::Meta,
        // Off macOS the model's "cmd" almost always means the primary shortcut key.
        #[cfg(not(target_os = "macos"))]
        Modifier::Cmd => enigo::Key::Control,
        Modifier::Ctrl => enigo::Key::Control,
        Modifier::Alt => enigo::Key::Alt,
        // Meta is the Windows key on Windows and Super on Linux.
        Modifier::Super => enigo::Key::Meta,
        Modifier::Shift => enigo::Key::Shift,
    }
}

fn key(k: &FKey) -> Result<enigo::Key, String> {
    use enigo::Key as K;
    Ok(match k {
        FKey::Char(c) => K::Unicode(*c),
        FKey::Named(n) => match n {
            NamedKey::Enter => K::Return,
            NamedKey::Tab => K::Tab,
            NamedKey::Escape => K::Escape,
            NamedKey::Backspace => K::Backspace,
            NamedKey::Delete => K::Delete,
            NamedKey::Space => K::Space,
            NamedKey::Up => K::UpArrow,
            NamedKey::Down => K::DownArrow,
            NamedKey::Left => K::LeftArrow,
            NamedKey::Right => K::RightArrow,
            NamedKey::Home => K::Home,
            NamedKey::End => K::End,
            NamedKey::PageUp => K::PageUp,
            NamedKey::PageDown => K::PageDown,
            NamedKey::F(n) => match n {
                1 => K::F1,
                2 => K::F2,
                3 => K::F3,
                4 => K::F4,
                5 => K::F5,
                6 => K::F6,
                7 => K::F7,
                8 => K::F8,
                9 => K::F9,
                10 => K::F10,
                11 => K::F11,
                12 => K::F12,
                _ => return Err(format!("f{n} is not supported")),
            },
        },
    })
}

/// Posted events are applied asynchronously, and enigo places button events at
/// the cursor position the OS reports. Clicking right after a move would land
/// on the old position, so wait until the move has been applied.
fn wait_for_cursor(e: &Enigo, x: i32, y: i32) -> Result<(), String> {
    const LIMIT: Duration = Duration::from_millis(100);
    let start = std::time::Instant::now();
    loop {
        if let Ok((cx, cy)) = e.location() {
            if (cx - x).abs() <= 1 && (cy - y).abs() <= 1 {
                return Ok(());
            }
            if start.elapsed() > LIMIT {
                return Err(format!(
                    "cursor did not reach {x},{y} (it is at {cx},{cy}), nothing was clicked"
                ));
            }
        } else if start.elapsed() > LIMIT {
            return Err("cannot read the cursor position".into());
        }
        thread::sleep(Duration::from_micros(200));
    }
}

impl InputSink for NativeInput {
    fn cursor(&mut self) -> Option<(i32, i32)> {
        self.enigo.location().ok()
    }

    fn apply(&mut self, op: &InputOp) -> Result<(), String> {
        let e = &mut self.enigo;
        let err = |x: enigo::InputError| x.to_string();
        match op {
            InputOp::MoveTo(x, y) => {
                e.move_mouse(*x, *y, Coordinate::Abs).map_err(err)?;
                wait_for_cursor(e, *x, *y)
            }
            InputOp::Click(b, n) => {
                for _ in 0..*n {
                    e.button(button(*b), Direction::Click).map_err(err)?;
                }
                Ok(())
            }
            InputOp::Down(b) => e.button(button(*b), Direction::Press).map_err(err),
            InputOp::Up(b) => e.button(button(*b), Direction::Release).map_err(err),
            InputOp::Text(t) => e.text(t).map_err(err),
            InputOp::Keys(combo) => {
                let mods: Vec<_> = combo.mods.iter().map(|m| modifier(*m)).collect();
                for m in &mods {
                    e.key(*m, Direction::Press).map_err(err)?;
                }
                let main = match &combo.key {
                    Some(k) => key(k).and_then(|k| e.key(k, Direction::Click).map_err(err)),
                    None => Ok(()),
                };
                // Always release modifiers, even if the main key failed.
                for m in mods.iter().rev() {
                    let _ = e.key(*m, Direction::Release);
                }
                main
            }
            InputOp::Scroll { dx, dy } => {
                if *dy != 0 {
                    e.scroll(*dy, Axis::Vertical).map_err(err)?;
                }
                if *dx != 0 {
                    e.scroll(*dx, Axis::Horizontal).map_err(err)?;
                }
                Ok(())
            }
            InputOp::SleepMs(ms) => {
                thread::sleep(Duration::from_millis(*ms));
                Ok(())
            }
        }
    }
}

/// Whether the physical or synthetic Escape key is down right now. None when
/// this platform has no way to read it yet.
#[cfg(target_os = "macos")]
pub fn escape_down() -> Option<bool> {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    }
    const COMBINED_SESSION: i32 = 0;
    const KVK_ESCAPE: u16 = 53;
    // SAFETY: a pure query of keyboard state with plain value arguments.
    Some(unsafe { CGEventSourceKeyState(COMBINED_SESSION, KVK_ESCAPE) })
}

#[cfg(target_os = "windows")]
pub fn escape_down() -> Option<bool> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetAsyncKeyState(key: i32) -> i16;
    }
    const VK_ESCAPE: i32 = 0x1B;
    // SAFETY: a pure query of keyboard state with a plain value argument.
    Some(unsafe { GetAsyncKeyState(VK_ESCAPE) } < 0)
}

/// X11 only. Wayland does not let a client read global key state, so there
/// it stays unsupported and the run asks for --no-kill-switch.
#[cfg(target_os = "linux")]
pub fn escape_down() -> Option<bool> {
    use std::cell::RefCell;
    const ESCAPE_KEYSYM: u32 = 0xff1b;

    fn open_x() -> Option<(xcb::Connection, u8)> {
        if std::env::var("XDG_SESSION_TYPE").ok().as_deref() == Some("wayland") {
            return None;
        }
        let (conn, _) = xcb::Connection::connect(None).ok()?;
        let setup = conn.get_setup();
        let (min, max) = (setup.min_keycode(), setup.max_keycode());
        let cookie = conn.send_request(&xcb::x::GetKeyboardMapping {
            first_keycode: min,
            count: max - min + 1,
        });
        let reply = conn.wait_for_reply(cookie).ok()?;
        let per = reply.keysyms_per_keycode().max(1) as usize;
        // Keycodes depend on the keyboard, so look Escape up instead of assuming 9.
        let code = reply
            .keysyms()
            .chunks(per)
            .position(|ks| ks.contains(&ESCAPE_KEYSYM))
            .map(|i| min + i as u8)
            .unwrap_or(9);
        Some((conn, code))
    }

    thread_local! {
        static X: RefCell<Option<Option<(xcb::Connection, u8)>>> = const { RefCell::new(None) };
    }
    X.with(|x| {
        let mut x = x.borrow_mut();
        let (conn, code) = x.get_or_insert_with(open_x).as_ref()?;
        let reply = conn
            .wait_for_reply(conn.send_request(&xcb::x::QueryKeymap {}))
            .ok()?;
        let keys = reply.keys();
        Some(keys[(*code / 8) as usize] & (1 << (*code % 8)) != 0)
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn escape_down() -> Option<bool> {
    None
}

/// Watches for a double Escape and fires the signal. Fails if this platform
/// cannot read the key.
pub fn watch_kill_switch(kill: Arc<freedive_core::kill::KillSignal>) -> Result<(), String> {
    if escape_down().is_none() {
        let why = if cfg!(target_os = "linux") {
            "the double Escape kill switch needs an X11 session (Wayland does not let apps read global keys)"
        } else {
            "the double Escape kill switch is not supported on this platform yet"
        };
        return Err(why.into());
    }
    thread::Builder::new()
        .name("kill-switch".into())
        .spawn(move || {
            let mut tap = freedive_core::kill::DoubleTap::default();
            while !kill.fired() {
                let down = escape_down().unwrap_or(false);
                if tap.sample(std::time::Instant::now(), down, kill.synthetic_escape()) {
                    kill.fire();
                }
                thread::sleep(Duration::from_millis(10));
            }
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}
