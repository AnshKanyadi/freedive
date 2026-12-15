//! Background mode: work inside one app while the user keeps the mouse and
//! keyboard. Frames come from that app's window only. Clicks go through the
//! accessibility API where the element supports it, and everything else is
//! posted to the app's process, so the real cursor never moves.
// Off macOS only the prompt note and the tests use what is below.
#![cfg_attr(not(all(target_os = "macos", feature = "native")), allow(dead_code))]

use freedive_core::action::{Key, KeyCombo, Modifier, NamedKey};

/// A window as listed by the OS.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
    /// Stacking order, higher is closer to the front.
    pub z: i32,
}

/// The front visible window of the app whose name contains `app`, ignoring
/// case. Tiny windows are palettes and tooltips, not where the work happens.
pub fn pick_window<'a>(windows: &'a [WindowInfo], app: &str) -> Option<&'a WindowInfo> {
    let want = app.to_lowercase();
    windows
        .iter()
        .filter(|w| !w.minimized && w.width >= 200 && w.height >= 150)
        .filter(|w| w.app.to_lowercase().contains(&want))
        // Keys go to the app's front window, so that is the one to watch.
        // Popovers and sheets are windows too but have no title, so a titled
        // window wins over them.
        .max_by_key(|w| (!w.title.is_empty(), w.z))
}

/// macOS virtual key codes on an ANSI layout. Posted key events need a code,
/// and shortcuts are matched by code, so this has to agree with the layout
/// most apps define their shortcuts against.
pub fn keycode(k: &Key) -> Option<u16> {
    Some(match k {
        Key::Named(n) => match n {
            NamedKey::Enter => 36,
            NamedKey::Tab => 48,
            NamedKey::Space => 49,
            NamedKey::Backspace => 51,
            NamedKey::Escape => 53,
            NamedKey::Delete => 117,
            NamedKey::Home => 115,
            NamedKey::End => 119,
            NamedKey::PageUp => 116,
            NamedKey::PageDown => 121,
            NamedKey::Left => 123,
            NamedKey::Right => 124,
            NamedKey::Down => 125,
            NamedKey::Up => 126,
            NamedKey::F(n) => match n {
                1 => 122,
                2 => 120,
                3 => 99,
                4 => 118,
                5 => 96,
                6 => 97,
                7 => 98,
                8 => 100,
                9 => 101,
                10 => 109,
                11 => 103,
                12 => 111,
                _ => return None,
            },
        },
        Key::Char(c) => match c.to_ascii_lowercase() {
            'a' => 0,
            's' => 1,
            'd' => 2,
            'f' => 3,
            'h' => 4,
            'g' => 5,
            'z' => 6,
            'x' => 7,
            'c' => 8,
            'v' => 9,
            'b' => 11,
            'q' => 12,
            'w' => 13,
            'e' => 14,
            'r' => 15,
            'y' => 16,
            't' => 17,
            '1' => 18,
            '2' => 19,
            '3' => 20,
            '4' => 21,
            '6' => 22,
            '5' => 23,
            '=' => 24,
            '9' => 25,
            '7' => 26,
            '-' => 27,
            '8' => 28,
            '0' => 29,
            ']' => 30,
            'o' => 31,
            'u' => 32,
            '[' => 33,
            'i' => 34,
            'p' => 35,
            'l' => 37,
            'j' => 38,
            '\'' => 39,
            'k' => 40,
            ';' => 41,
            '\\' => 42,
            ',' => 43,
            '/' => 44,
            'n' => 45,
            'm' => 46,
            '.' => 47,
            '`' => 50,
            _ => return None,
        },
    })
}

/// CGEventFlags for the combo's modifiers.
pub fn flags(combo: &KeyCombo) -> u64 {
    combo.mods.iter().fold(0, |f, m| {
        f | match m {
            Modifier::Shift => 0x0002_0000,
            Modifier::Ctrl => 0x0004_0000,
            Modifier::Alt => 0x0008_0000,
            Modifier::Cmd | Modifier::Super => 0x0010_0000,
        }
    })
}

/// Text as UTF-16 pieces small enough for one key event each. Newlines are
/// split out, since apps only act on them as a real Return key.
pub fn text_pieces(text: &str) -> Vec<Result<Vec<u16>, ()>> {
    // Key events carry at most 20 UTF-16 units. Pieces end on char boundaries.
    const MAX: usize = 20;
    let mut out = Vec::new();
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push(Err(()));
        }
        let mut cur: Vec<u16> = Vec::new();
        for c in line.chars() {
            let mut buf = [0u16; 2];
            let units = c.encode_utf16(&mut buf);
            if cur.len() + units.len() > MAX {
                out.push(Ok(std::mem::take(&mut cur)));
            }
            cur.extend_from_slice(units);
        }
        if !cur.is_empty() {
            out.push(Ok(cur));
        }
    }
    out
}

/// Added to the system prompt, since the model otherwise reaches for global
/// shortcuts that a single app never receives.
pub fn prompt_note(app: &str) -> String {
    format!(
        "\n\nBackground mode: you only see and control the app \"{app}\", while the user keeps using the rest of the computer. \
         The screenshot shows only its window. System shortcuts such as cmd+space and cmd+tab, and other apps, are not available. \
         Do everything inside this app, for example cmd+l for its address bar or cmd+t for a new tab. Do not open new windows, you would not see them."
    )
}

#[cfg(all(target_os = "macos", feature = "native"))]
pub use mac::{BackgroundInput, WindowScreen};

#[cfg(all(target_os = "macos", feature = "native"))]
mod mac {
    use super::*;
    use freedive_core::action::MouseButton;
    use freedive_core::engine::{Captured, ScreenSource};
    use freedive_core::frame::MonitorInfo;
    use freedive_core::input::{InputOp, InputSink};
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::time::Duration;

    /// Where one window is now. Every window getter in xcap copies the whole
    /// window list, so asking only this window's two keeps a click fast.
    fn window_origin(id: u32) -> Option<(i32, i32)> {
        let w = xcap::Window::all()
            .ok()?
            .into_iter()
            .find(|w| w.id().ok() == Some(id))?;
        Some((w.x().ok()?, w.y().ok()?))
    }

    fn list() -> Result<Vec<WindowInfo>, String> {
        let ws = xcap::Window::all().map_err(|e| e.to_string())?;
        Ok(ws
            .iter()
            .filter_map(|w| {
                Some(WindowInfo {
                    id: w.id().ok()?,
                    pid: w.pid().ok()?,
                    app: w.app_name().unwrap_or_default(),
                    title: w.title().unwrap_or_default(),
                    x: w.x().ok()?,
                    y: w.y().ok()?,
                    width: w.width().ok()?,
                    height: w.height().ok()?,
                    minimized: w.is_minimized().unwrap_or(false),
                    z: w.z().unwrap_or(i32::MIN),
                })
            })
            .collect())
    }

    fn find(app: &str) -> Result<WindowInfo, String> {
        let ws = list()?;
        pick_window(&ws, app).cloned().ok_or_else(|| {
            let mut apps: Vec<&str> = ws.iter().map(|w| w.app.as_str()).collect();
            apps.sort();
            apps.dedup();
            format!(
                "no open window of an app named like \"{app}\". Open apps with windows: {}",
                apps.join(", ")
            )
        })
    }

    /// Frames of one window. The window keeps the position it had at start as
    /// the session's coordinate space. The input side follows later moves.
    pub struct WindowScreen {
        id: u32,
        monitor: MonitorInfo,
    }

    impl WindowScreen {
        pub fn open(app: &str) -> Result<Self, String> {
            let w = find(app)?;
            let s = Self {
                id: w.id,
                monitor: MonitorInfo {
                    x: w.x,
                    y: w.y,
                    width: w.width,
                    height: w.height,
                    scale: 1.0,
                },
            };
            let mut s = s;
            let first = s.grab_window()?;
            s.monitor.scale = first.width as f32 / w.width.max(1) as f32;
            eprintln!(
                "background mode: {} \"{}\" ({}x{})",
                w.app, w.title, w.width, w.height
            );
            Ok(s)
        }

        fn grab_window(&mut self) -> Result<Captured, String> {
            let ws = xcap::Window::all().map_err(|e| e.to_string())?;
            let w = ws
                .into_iter()
                .find(|w| w.id().ok() == Some(self.id))
                .ok_or("the window was closed")?;
            let img = w.capture_image().map_err(|e| e.to_string())?;
            let (width, height) = img.dimensions();
            Ok(Captured {
                width,
                height,
                pixels: Arc::new(img.into_raw()),
            })
        }
    }

    impl ScreenSource for WindowScreen {
        fn monitor(&self) -> MonitorInfo {
            self.monitor
        }

        fn grab(&mut self) -> Result<Captured, String> {
            self.grab_window()
        }
    }

    type Ref = *const c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(r: Ref);
        fn CFStringCreateWithBytes(
            alloc: Ref,
            bytes: *const u8,
            len: isize,
            encoding: u32,
            external: bool,
        ) -> Ref;
        fn CFArrayGetCount(a: Ref) -> isize;
        fn CFArrayGetValueAtIndex(a: Ref, i: isize) -> Ref;
        fn CFEqual(a: Ref, b: Ref) -> bool;
        static kCFBooleanTrue: Ref;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXUIElementCreateApplication(pid: i32) -> Ref;
        fn AXUIElementCopyElementAtPosition(app: Ref, x: f32, y: f32, out: *mut Ref) -> i32;
        fn AXUIElementCopyActionNames(el: Ref, out: *mut Ref) -> i32;
        fn AXUIElementPerformAction(el: Ref, action: Ref) -> i32;
        fn AXUIElementCopyAttributeValue(el: Ref, attr: Ref, out: *mut Ref) -> i32;
        fn AXUIElementSetAttributeValue(el: Ref, attr: Ref, value: Ref) -> i32;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceCreate(state: i32) -> Ref;
        fn CGEventCreateKeyboardEvent(src: Ref, key: u16, down: bool) -> Ref;
        fn CGEventKeyboardSetUnicodeString(ev: Ref, len: usize, s: *const u16);
        fn CGEventSetFlags(ev: Ref, flags: u64);
        fn CGEventCreateMouseEvent(src: Ref, kind: u32, at: CGPoint, button: u32) -> Ref;
        fn CGEventCreateScrollWheelEvent2(
            src: Ref,
            units: u32,
            count: u32,
            w1: i32,
            w2: i32,
            w3: i32,
        ) -> Ref;
        fn CGEventSetLocation(ev: Ref, at: CGPoint);
        fn CGEventSetIntegerValueField(ev: Ref, field: u32, value: i64);
        fn CGEventPostToPid(pid: i32, ev: Ref);
    }

    /// Owns one CoreFoundation reference.
    struct Cf(Ref);

    impl Cf {
        fn new(r: Ref) -> Option<Self> {
            (!r.is_null()).then_some(Self(r))
        }
    }

    impl Drop for Cf {
        fn drop(&mut self) {
            // SAFETY: built only from a non-null reference we own (a Create or Copy result).
            unsafe { CFRelease(self.0) }
        }
    }

    fn cfstr(s: &str) -> Cf {
        const UTF8: u32 = 0x0800_0100;
        // SAFETY: the bytes outlive the call, which copies them.
        let r = unsafe {
            CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, false)
        };
        Cf::new(r).expect("CFString from valid UTF-8")
    }

    const MOUSE_DOWN: [u32; 3] = [1, 3, 25];
    const MOUSE_UP: [u32; 3] = [2, 4, 26];
    const CLICK_STATE: u32 = 1;

    fn button_index(b: MouseButton) -> usize {
        match b {
            MouseButton::Left => 0,
            MouseButton::Right => 1,
            MouseButton::Middle => 2,
        }
    }

    pub struct BackgroundInput {
        pid: i32,
        app: Cf,
        source: Cf,
        /// Window origin when the session started, which the engine maps to.
        origin: (i32, i32),
        window_id: u32,
        /// Where the model last pointed, in global points at the start origin.
        at: (i32, i32),
        held: Option<MouseButton>,
    }

    // SAFETY: the CF references are only used from the executor thread that
    // builds and owns this sink. They are moved there once, never shared.
    unsafe impl Send for BackgroundInput {}

    impl BackgroundInput {
        pub fn open(app: &str) -> Result<Self, String> {
            // SAFETY: plain query, no arguments.
            if !unsafe { AXIsProcessTrusted() } {
                return Err("background mode needs Accessibility permission for this terminal (System Settings, Privacy and Security, Accessibility)".into());
            }
            let w = find(app)?;
            let pid = w.pid as i32;
            // SAFETY: creates a new reference we own. A private source keeps
            // our posted modifiers separate from the user's real key state.
            let app_ref = Cf::new(unsafe { AXUIElementCreateApplication(pid) })
                .ok_or("could not reach the app through accessibility")?;
            let source = Cf::new(unsafe { CGEventSourceCreate(-1) })
                .ok_or("could not create an event source")?;
            Ok(Self {
                pid,
                app: app_ref,
                source,
                origin: (w.x, w.y),
                window_id: w.id,
                at: (w.x, w.y),
                held: None,
            })
        }

        /// The target point in current global coordinates, following the
        /// window if it moved since the session started.
        fn point(&self) -> CGPoint {
            let now = window_origin(self.window_id).unwrap_or(self.origin);
            CGPoint {
                x: (self.at.0 + now.0 - self.origin.0) as f64,
                y: (self.at.1 + now.1 - self.origin.1) as f64,
            }
        }

        fn post(&self, ev: Option<Cf>) -> Result<(), String> {
            let ev = ev.ok_or("could not create the event")?;
            // SAFETY: a valid event we own, posted to a process id.
            unsafe { CGEventPostToPid(self.pid, ev.0) };
            // The app reads its queue in order, a short gap keeps fast apps from merging events.
            std::thread::sleep(Duration::from_millis(2));
            Ok(())
        }

        fn mouse(&self, kind: u32, button: u32, clicks: u8, at: CGPoint) -> Result<(), String> {
            // SAFETY: creates a new event we own.
            let ev = Cf::new(unsafe { CGEventCreateMouseEvent(self.source.0, kind, at, button) });
            if let Some(e) = &ev {
                // SAFETY: valid event, documented field.
                unsafe { CGEventSetIntegerValueField(e.0, CLICK_STATE, clicks.max(1) as i64) };
            }
            self.post(ev)
        }

        fn key(&self, code: u16, flags: u64, unicode: Option<&[u16]>) -> Result<(), String> {
            for down in [true, false] {
                // SAFETY: creates a new event we own, then sets fields on it.
                let ev = Cf::new(unsafe { CGEventCreateKeyboardEvent(self.source.0, code, down) });
                if let Some(e) = &ev {
                    unsafe {
                        CGEventSetFlags(e.0, flags);
                        if let Some(u) = unicode {
                            CGEventKeyboardSetUnicodeString(e.0, u.len(), u.as_ptr());
                        }
                    }
                }
                self.post(ev)?;
            }
            Ok(())
        }

        /// Presses the element under the point through accessibility, walking
        /// up a few parents since the hit is often a label inside a button.
        /// Returns false when nothing there can be pressed.
        fn ax_press(&self, at: CGPoint) -> bool {
            let mut hit: Ref = std::ptr::null();
            // SAFETY: out pointer is valid. A non-null result is ours to release.
            let err = unsafe {
                AXUIElementCopyElementAtPosition(self.app.0, at.x as f32, at.y as f32, &mut hit)
            };
            let Some(mut el) = (err == 0).then(|| Cf::new(hit)).flatten() else {
                return false;
            };
            let press = cfstr("AXPress");
            let parent_attr = cfstr("AXParent");
            for _ in 0..4 {
                if role_is_text(&el) {
                    // Pressing a web field focuses it while the app stays in
                    // the background. Setting AXFocused also works but brings
                    // the app to the front, so it is only the fallback.
                    if has_action(&el, &press) {
                        // SAFETY: valid element and action name.
                        if unsafe { AXUIElementPerformAction(el.0, press.0) } == 0 {
                            return true;
                        }
                    }
                    let focused = cfstr("AXFocused");
                    // SAFETY: valid element, attribute and boolean constant.
                    let ok =
                        unsafe { AXUIElementSetAttributeValue(el.0, focused.0, kCFBooleanTrue) };
                    return ok == 0;
                }
                if has_action(&el, &press) {
                    // SAFETY: valid element and action name.
                    return unsafe { AXUIElementPerformAction(el.0, press.0) } == 0;
                }
                let mut parent: Ref = std::ptr::null();
                // SAFETY: out pointer is valid. A non-null result is ours.
                let err =
                    unsafe { AXUIElementCopyAttributeValue(el.0, parent_attr.0, &mut parent) };
                match (err == 0).then(|| Cf::new(parent)).flatten() {
                    Some(p) => el = p,
                    None => return false,
                }
            }
            false
        }
    }

    fn has_action(el: &Cf, action: &Cf) -> bool {
        let mut names: Ref = std::ptr::null();
        // SAFETY: out pointer is valid. A non-null array is ours to release.
        if unsafe { AXUIElementCopyActionNames(el.0, &mut names) } != 0 {
            return false;
        }
        let Some(names) = Cf::new(names) else {
            return false;
        };
        // SAFETY: a valid CFArray of CFStrings, read within its count.
        unsafe {
            (0..CFArrayGetCount(names.0))
                .any(|i| CFEqual(CFArrayGetValueAtIndex(names.0, i), action.0))
        }
    }

    fn role_is_text(el: &Cf) -> bool {
        let attr = cfstr("AXRole");
        let mut role: Ref = std::ptr::null();
        // SAFETY: out pointer is valid. A non-null result is ours.
        if unsafe { AXUIElementCopyAttributeValue(el.0, attr.0, &mut role) } != 0 {
            return false;
        }
        let Some(role) = Cf::new(role) else {
            return false;
        };
        ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"]
            .iter()
            // SAFETY: both are valid CF objects.
            .any(|r| unsafe { CFEqual(role.0, cfstr(r).0) })
    }

    impl InputSink for BackgroundInput {
        /// The user owns the real cursor in background mode, so there is
        /// nothing to watch for a takeover.
        fn cursor(&mut self) -> Option<(i32, i32)> {
            None
        }

        fn apply(&mut self, op: &InputOp) -> Result<(), String> {
            match op {
                InputOp::MoveTo(x, y) => {
                    self.at = (*x, *y);
                    if let Some(b) = self.held {
                        // Dragged, so the app sees the move with the button down.
                        let kind = [6, 7, 27][button_index(b)];
                        self.mouse(kind, button_index(b) as u32, 1, self.point())?;
                    }
                    Ok(())
                }
                InputOp::Click(b, n) => {
                    let at = self.point();
                    if *b == MouseButton::Left && *n == 1 && self.ax_press(at) {
                        return Ok(());
                    }
                    let i = button_index(*b);
                    for k in 1..=(*n).max(1) {
                        self.mouse(MOUSE_DOWN[i], i as u32, k, at)?;
                        self.mouse(MOUSE_UP[i], i as u32, k, at)?;
                    }
                    Ok(())
                }
                InputOp::Down(b) => {
                    self.held = Some(*b);
                    let i = button_index(*b);
                    self.mouse(MOUSE_DOWN[i], i as u32, 1, self.point())
                }
                InputOp::Up(b) => {
                    self.held = None;
                    let i = button_index(*b);
                    self.mouse(MOUSE_UP[i], i as u32, 1, self.point())
                }
                InputOp::Text(t) => {
                    for piece in text_pieces(t) {
                        match piece {
                            Ok(units) => self.key(0, 0, Some(&units))?,
                            Err(()) => self.key(36, 0, None)?,
                        }
                    }
                    Ok(())
                }
                InputOp::Keys(combo) => {
                    let code = match &combo.key {
                        Some(k) => keycode(k).ok_or_else(|| format!("no key code for {k:?}"))?,
                        None => return Err("a shortcut needs a key besides modifiers".into()),
                    };
                    self.key(code, flags(combo), None)
                }
                InputOp::Scroll { dx, dy } => {
                    // SAFETY: creates a new event we own. Lines, negated like
                    // the foreground path so positive dy scrolls down.
                    let ev = Cf::new(unsafe {
                        CGEventCreateScrollWheelEvent2(self.source.0, 1, 2, -*dy, -*dx, 0)
                    });
                    if let Some(e) = &ev {
                        unsafe { CGEventSetLocation(e.0, self.point()) };
                    }
                    self.post(ev)
                }
                InputOp::SleepMs(ms) => {
                    std::thread::sleep(Duration::from_millis(*ms));
                    Ok(())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(app: &str, w: u32, h: u32, minimized: bool, z: i32) -> WindowInfo {
        WindowInfo {
            id: w,
            pid: 1,
            app: app.into(),
            title: String::new(),
            x: 0,
            y: 0,
            width: w,
            height: h,
            minimized,
            z,
        }
    }

    #[test]
    fn picks_the_front_visible_window_of_the_app() {
        let ws = vec![
            win("Safari", 1300, 900, false, 1),
            win("Safari", 1200, 800, true, 9),
            win("Safari", 900, 700, false, 5),
            win("Safari", 100, 40, false, 8),
            win("Finder", 2000, 1200, false, 10),
        ];
        assert_eq!(pick_window(&ws, "safari").unwrap().width, 900);
        let mut popover = win("Safari", 266, 578, false, 7);
        popover.title.clear();
        let mut titled = ws.clone();
        for w in &mut titled {
            w.title = "page".into();
        }
        titled.push(popover);
        assert_eq!(pick_window(&titled, "safari").unwrap().width, 900);
        assert!(pick_window(&ws, "notes").is_none());
    }

    #[test]
    fn shortcuts_map_to_codes_and_flags() {
        let c = KeyCombo::parse("cmd+shift+t").unwrap();
        assert_eq!(keycode(c.key.as_ref().unwrap()), Some(17));
        assert_eq!(flags(&c), 0x0010_0000 | 0x0002_0000);
        let l = KeyCombo::parse("cmd+L").unwrap();
        assert_eq!(keycode(l.key.as_ref().unwrap()), Some(37));
        assert_eq!(keycode(&Key::Named(NamedKey::Enter)), Some(36));
        assert_eq!(keycode(&Key::Char('§')), None);
    }

    #[test]
    fn text_splits_on_newlines_and_size() {
        let p = text_pieces("hello\nworld");
        assert_eq!(p.len(), 3);
        assert_eq!(p[1], Err(()));
        let long = "a".repeat(45);
        let p = text_pieces(&long);
        assert_eq!(
            p.iter()
                .map(|x| x.as_ref().unwrap().len())
                .collect::<Vec<_>>(),
            vec![20, 20, 5]
        );
        // A character outside the BMP is two units and is never split.
        let emoji = format!("{}{}", "a".repeat(19), "😀");
        let p = text_pieces(&emoji);
        assert_eq!(p[0].as_ref().unwrap().len(), 19);
        assert_eq!(p[1].as_ref().unwrap().len(), 2);
    }
}
