//! Menu bar app. Each request runs as a `freedive run --json-events` child,
//! so the tray shares the CLI's engine, permissions, kill switch and replay.
// Without the tray feature only the tests use the state below.
#![cfg_attr(not(feature = "tray"), allow(dead_code))]

use serde_json::Value;

/// What the menu shows, driven by the child's JSON events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrayState {
    pub running: bool,
    pub listening: bool,
    pub status: String,
    /// An action waiting for the user's yes or no.
    pub confirm: Option<String>,
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_string(),
    }
}

impl TrayState {
    pub fn idle() -> Self {
        Self {
            status: "Idle".into(),
            ..Default::default()
        }
    }

    pub fn started(&mut self, what: &str) {
        self.running = true;
        self.confirm = None;
        self.status = short(what, 40);
    }

    pub fn apply(&mut self, ev: &Value) {
        let text = |k: &str| ev.get(k).and_then(Value::as_str).unwrap_or_default();
        match ev.get("type").and_then(Value::as_str).unwrap_or_default() {
            "ready" if self.listening => self.status = "Listening".into(),
            "ready" => self.status = "Working".into(),
            "acted" => self.status = short(text("action"), 40),
            "transcript" => self.status = format!("Says: {}", short(text("text"), 34)),
            "heard" => self.status = format!("Heard: {}", short(text("text"), 33)),
            "confirm" => {
                self.confirm = Some(text("action").to_string());
                self.status = "Waiting for you to allow an action".into();
            }
            "declined" => {
                self.confirm = None;
                self.status = "Declined".into();
            }
            "took_over" => self.status = "Paused, you moved the mouse".into(),
            "done" => self.status = format!("Done: {}", short(text("summary"), 34)),
            "error" => self.status = format!("Error: {}", short(text("message"), 34)),
            "killed" => self.status = "Stopped".into(),
            "replayed" if ev["finished"] == true => {
                self.status = format!("Replayed {} saved steps", ev["steps"])
            }
            "replayed" => self.status = "Replay stopped, the model takes over".into(),
            _ => {}
        }
    }

    /// The child is gone, keep its last status unless it said nothing useful.
    pub fn exited(&mut self) {
        self.running = false;
        self.listening = false;
        self.confirm = None;
        if matches!(self.status.as_str(), "Working" | "Listening") || self.status.is_empty() {
            self.status = "Idle".into();
        }
    }

    /// Lines to write to the child's stdin to stop it. A pending confirmation
    /// would take the first line as its answer, so deny it first.
    pub fn stop_lines(&self) -> &'static str {
        if self.confirm.is_some() {
            "n\n/quit\n"
        } else {
            "/quit\n"
        }
    }
}

/// Quotes text for an AppleScript string literal.
pub fn applescript_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Quotes text for a PowerShell single quoted string.
pub fn powershell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(feature = "tray")]
pub use ui::{run, TrayArgs};

#[cfg(any(feature = "tray", test))]
const ICON_PX: u32 = 32;

#[cfg(any(feature = "tray", test))]
/// The logo: a pointer cut by a waterline, in the 120 unit box of assets/logo.svg.
const POINTER: [(f32, f32); 7] = [
    (30.0, 8.0),
    (30.0, 100.0),
    (52.0, 80.0),
    (67.0, 112.0),
    (83.0, 105.0),
    (69.0, 74.0),
    (98.0, 74.0),
];
#[cfg(any(feature = "tray", test))]
/// Half the logo's stroke width, which is what rounds its corners.
const ROUND: f32 = 4.0;
#[cfg(any(feature = "tray", test))]
const WATER: std::ops::Range<f32> = 56.0..66.0;

#[cfg(any(feature = "tray", test))]
fn in_pointer(x: f32, y: f32) -> bool {
    let n = POINTER.len();
    let mut inside = false;
    let mut near = false;
    for i in 0..n {
        let (ax, ay) = POINTER[i];
        let (bx, by) = POINTER[(i + 1) % n];
        if (ay > y) != (by > y) && x < ax + (y - ay) * (bx - ax) / (by - ay) {
            inside = !inside;
        }
        let (dx, dy) = (bx - ax, by - ay);
        let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (px, py) = (ax + t * dx - x, ay + t * dy - y);
        near |= px * px + py * py <= ROUND * ROUND;
    }
    inside || near
}

#[cfg(any(feature = "tray", test))]
/// On macOS it is a template, drawn from alpha only and tinted by the system.
/// Elsewhere the colours have to show on light and dark bars.
fn icon_rgba() -> Vec<u8> {
    let (above, below): ([u8; 3], [u8; 3]) = if cfg!(target_os = "macos") {
        ([0, 0, 0], [0, 0, 0])
    } else {
        ([29, 99, 237], [76, 141, 255])
    };
    const N: u32 = ICON_PX;
    const SS: u32 = 4;
    // The pointer spans y 4..116 and is centred on x 64, y 60.
    let scale = 112.0 / (N as f32 - 2.0);
    let mut rgba = vec![0u8; (N * N * 4) as usize];
    for py in 0..N {
        for px in 0..N {
            let mut hits = 0;
            let mut low = false;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x =
                        64.0 + (px as f32 + (sx as f32 + 0.5) / SS as f32 - N as f32 / 2.0) * scale;
                    let y =
                        60.0 + (py as f32 + (sy as f32 + 0.5) / SS as f32 - N as f32 / 2.0) * scale;
                    if !WATER.contains(&y) && in_pointer(x, y) {
                        hits += 1;
                        low |= y >= WATER.end;
                    }
                }
            }
            if hits > 0 {
                let i = ((py * N + px) * 4) as usize;
                rgba[i..i + 3].copy_from_slice(if low { &below } else { &above });
                rgba[i + 3] = (hits * 255 / (SS * SS)) as u8;
            }
        }
    }
    rgba
}

#[cfg(feature = "tray")]
mod ui {
    use super::*;
    use anyhow::{anyhow, Result};
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use tao::event::{Event, StartCause};
    use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

    pub struct TrayArgs {
        pub model: String,
        pub replay: bool,
    }

    #[derive(Debug)]
    enum UserEvent {
        Menu(MenuEvent),
        Child(Value),
        ChildExited,
        /// Text from the request dialog, None when cancelled.
        Request(Option<String>),
        /// Answer from the confirmation dialog.
        Answer(bool),
    }

    struct Items {
        status: MenuItem,
        request: MenuItem,
        listen: CheckMenuItem,
        allow: MenuItem,
        deny: MenuItem,
        stop: MenuItem,
        replay: CheckMenuItem,
        quit: MenuItem,
    }

    struct Running {
        child: Child,
        stdin: ChildStdin,
    }

    fn icon() -> Icon {
        Icon::from_rgba(icon_rgba(), ICON_PX, ICON_PX).expect("valid icon")
    }

    fn log_file() -> Option<std::fs::File> {
        let dir = crate::default_traces_dir().parent()?.to_path_buf();
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("tray.log"))
            .ok()
    }

    fn spawn_child(
        args: &TrayArgs,
        replay: bool,
        task: Option<&str>,
        proxy: EventLoopProxy<UserEvent>,
    ) -> Result<Running> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(["run", "--json-events", "--model", &args.model]);
        match task {
            Some(t) => {
                cmd.args(["--task", t]);
            }
            None => {
                cmd.arg("--voice");
            }
        }
        if replay {
            cmd.arg("--replay");
        }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        match log_file() {
            Some(f) => cmd.stderr(f),
            None => cmd.stderr(Stdio::null()),
        };
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = proxy.send_event(UserEvent::Child(v));
                }
            }
            let _ = proxy.send_event(UserEvent::ChildExited);
        });
        Ok(Running { child, stdin })
    }

    /// Native text prompt, blocking. None when cancelled.
    fn ask_text(prompt: &str) -> Option<String> {
        let out = if cfg!(target_os = "macos") {
            Command::new("osascript")
                .arg("-e")
                .arg(format!(
                    "text returned of (display dialog {} default answer \"\" with title \"freedive\" buttons {{\"Cancel\", \"Run\"}} default button \"Run\")",
                    applescript_quote(prompt)
                ))
                .output()
        } else if cfg!(windows) {
            Command::new("powershell")
                .args(["-NoProfile", "-Command"])
                .arg(format!(
                    "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.Interaction]::InputBox({}, 'freedive')",
                    powershell_quote(prompt)
                ))
                .output()
        } else {
            Command::new("zenity")
                .args(["--entry", "--title", "freedive", "--text", prompt])
                .output()
        };
        let out = out.ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !text.is_empty()).then_some(text)
    }

    /// Native allow or deny prompt, blocking. Anything but Allow is a no.
    fn ask_allow(action: &str) -> bool {
        let msg = format!("freedive wants to: {action}");
        let out = if cfg!(target_os = "macos") {
            Command::new("osascript")
                .arg("-e")
                .arg(format!(
                    "button returned of (display dialog {} with title \"freedive\" buttons {{\"Deny\", \"Allow\"}} default button \"Deny\" with icon caution)",
                    applescript_quote(&msg)
                ))
                .output()
        } else if cfg!(windows) {
            Command::new("powershell")
                .args(["-NoProfile", "-Command"])
                .arg(format!(
                    "Add-Type -AssemblyName PresentationFramework; [System.Windows.MessageBox]::Show({}, 'freedive', 'YesNo', 'Warning')",
                    powershell_quote(&msg)
                ))
                .output()
        } else {
            Command::new("zenity")
                .args([
                    "--question",
                    "--title",
                    "freedive",
                    "--ok-label",
                    "Allow",
                    "--cancel-label",
                    "Deny",
                    "--text",
                ])
                .arg(&msg)
                .output()
        };
        match out {
            Ok(o) if cfg!(target_os = "linux") => o.status.success(),
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout);
                o.status.success() && (s.trim() == "Allow" || s.trim() == "Yes")
            }
            Err(_) => false,
        }
    }

    fn refresh(items: &Items, tray: Option<&TrayIcon>, st: &TrayState) {
        items.status.set_text(&st.status);
        items.request.set_enabled(!st.running);
        items.listen.set_checked(st.listening);
        items.listen.set_enabled(!st.running || st.listening);
        items.allow.set_enabled(st.confirm.is_some());
        items.deny.set_enabled(st.confirm.is_some());
        items.stop.set_enabled(st.running);
        if let Some(t) = tray {
            let _ = t.set_tooltip(Some(format!("freedive: {}", st.status)));
            // A dot next to the icon while something runs, so it is visible at a glance.
            t.set_title(st.running.then_some("\u{25CF}"));
        }
    }

    fn write_child(run: &mut Option<Running>, s: &str) {
        if let Some(r) = run.as_mut() {
            let _ = r.stdin.write_all(s.as_bytes());
            let _ = r.stdin.flush();
        }
    }

    pub fn run(args: TrayArgs) -> Result<()> {
        let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
        let proxy = event_loop.create_proxy();
        {
            let proxy = proxy.clone();
            MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
                let _ = proxy.send_event(UserEvent::Menu(e));
            })));
        }

        let items = Items {
            status: MenuItem::new("Idle", false, None),
            request: MenuItem::new("New request...", true, None),
            listen: CheckMenuItem::new("Listen (voice)", true, false, None),
            allow: MenuItem::new("Allow", false, None),
            deny: MenuItem::new("Deny", false, None),
            stop: MenuItem::new("Stop", false, None),
            replay: CheckMenuItem::new("Replay finished requests", true, args.replay, None),
            quit: MenuItem::new("Quit freedive", true, None),
        };
        let menu = Menu::new();
        let sep = PredefinedMenuItem::separator;
        menu.append(&items.status)?;
        menu.append(&sep())?;
        menu.append(&items.request)?;
        menu.append(&items.listen)?;
        menu.append(&items.allow)?;
        menu.append(&items.deny)?;
        menu.append(&items.stop)?;
        menu.append(&sep())?;
        menu.append(&items.replay)?;
        menu.append(&items.quit)?;

        let mut tray: Option<TrayIcon> = None;
        let mut menu = Some(menu);
        let mut st = TrayState::idle();
        let mut child: Option<Running> = None;

        event_loop.run(move |event, _, flow| {
            *flow = ControlFlow::Wait;
            match event {
                // The icon must be created once the loop runs, not before.
                Event::NewEvents(StartCause::Init) => {
                    let builder = TrayIconBuilder::new()
                        .with_tooltip("freedive")
                        .with_menu(Box::new(menu.take().expect("menu built once")));
                    #[cfg(target_os = "macos")]
                    let builder = builder.with_icon_templated(icon());
                    #[cfg(not(target_os = "macos"))]
                    let builder = builder.with_icon(icon());
                    let built = builder.build();
                    match built {
                        Ok(t) => tray = Some(t),
                        Err(e) => {
                            eprintln!("could not create the menu bar icon: {e}");
                            *flow = ControlFlow::Exit;
                        }
                    }
                }
                Event::UserEvent(ev) => {
                    match ev {
                        UserEvent::Menu(m) => {
                            let id = m.id;
                            if id == *items.request.id() {
                                let proxy = proxy.clone();
                                thread::spawn(move || {
                                    let text = ask_text("What should freedive do?");
                                    let _ = proxy.send_event(UserEvent::Request(text));
                                });
                            } else if id == *items.listen.id() {
                                if st.listening {
                                    write_child(&mut child, st.stop_lines());
                                } else if child.is_none() {
                                    match spawn_child(
                                        &args,
                                        items.replay.is_checked(),
                                        None,
                                        proxy.clone(),
                                    ) {
                                        Ok(r) => {
                                            child = Some(r);
                                            st.listening = true;
                                            st.started("Starting voice");
                                        }
                                        Err(e) => st.status = format!("Error: {e}"),
                                    }
                                }
                            } else if id == *items.allow.id() || id == *items.deny.id() {
                                if st.confirm.take().is_some() {
                                    let yes = id == *items.allow.id();
                                    write_child(&mut child, if yes { "y\n" } else { "n\n" });
                                }
                            } else if id == *items.stop.id() {
                                write_child(&mut child, st.stop_lines());
                                st.confirm = None;
                                // A child that does not stop on request is ended.
                                if let Some(r) = child.as_mut() {
                                    let pid = r.child.id();
                                    let proxy = proxy.clone();
                                    thread::spawn(move || {
                                        thread::sleep(Duration::from_secs(5));
                                        let _ = proxy.send_event(UserEvent::Child(
                                            serde_json::json!({ "type": "force_stop", "pid": pid }),
                                        ));
                                    });
                                }
                            } else if id == *items.quit.id() {
                                if let Some(mut r) = child.take() {
                                    let _ = r.stdin.write_all(st.stop_lines().as_bytes());
                                    let _ = r.stdin.flush();
                                    thread::sleep(Duration::from_millis(500));
                                    let _ = r.child.kill();
                                    let _ = r.child.wait();
                                }
                                *flow = ControlFlow::Exit;
                            }
                        }
                        UserEvent::Request(Some(text)) if child.is_none() => {
                            match spawn_child(
                                &args,
                                items.replay.is_checked(),
                                Some(&text),
                                proxy.clone(),
                            ) {
                                Ok(r) => {
                                    child = Some(r);
                                    st.started(&text);
                                }
                                Err(e) => st.status = format!("Error: {e}"),
                            }
                        }
                        UserEvent::Request(_) => {}
                        UserEvent::Child(v) if v["type"] == "force_stop" => {
                            let same = child.as_ref().map(|r| r.child.id())
                                == v["pid"].as_u64().map(|p| p as u32);
                            if same {
                                if let Some(r) = child.as_mut() {
                                    let _ = r.child.kill();
                                }
                            }
                        }
                        UserEvent::Child(v) => {
                            st.apply(&v);
                            if let (Some(action), "confirm") =
                                (st.confirm.clone(), v["type"].as_str().unwrap_or(""))
                            {
                                let proxy = proxy.clone();
                                thread::spawn(move || {
                                    let yes = ask_allow(&action);
                                    let _ = proxy.send_event(UserEvent::Answer(yes));
                                });
                            }
                        }
                        UserEvent::Answer(yes) => {
                            // Ignored if the menu already answered.
                            if st.confirm.take().is_some() {
                                write_child(&mut child, if yes { "y\n" } else { "n\n" });
                            }
                        }
                        UserEvent::ChildExited => {
                            if let Some(mut r) = child.take() {
                                let _ = r.child.wait();
                            }
                            st.exited();
                        }
                    }
                    refresh(&items, tray.as_ref(), &st);
                }
                _ => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_follows_events() {
        let mut st = TrayState::idle();
        st.started("open example.com in safari");
        assert!(st.running);
        st.apply(&json!({"type": "ready"}));
        assert_eq!(st.status, "Working");
        st.apply(&json!({"type": "acted", "action": "press cmd+space"}));
        assert_eq!(st.status, "press cmd+space");
        st.apply(&json!({"type": "confirm", "action": "press enter"}));
        assert_eq!(st.confirm.as_deref(), Some("press enter"));
        assert_eq!(st.stop_lines(), "n\n/quit\n");
        st.apply(&json!({"type": "declined", "action": "press enter"}));
        assert_eq!(st.confirm, None);
        assert_eq!(st.stop_lines(), "/quit\n");
        st.apply(&json!({"type": "done", "summary": "opened it"}));
        st.exited();
        assert!(!st.running);
        assert_eq!(st.status, "Done: opened it");
    }

    #[test]
    fn a_silent_exit_goes_back_to_idle() {
        let mut st = TrayState::idle();
        st.listening = true;
        st.started("voice");
        st.apply(&json!({"type": "ready"}));
        assert_eq!(st.status, "Listening");
        st.exited();
        assert_eq!(st.status, "Idle");
        assert!(!st.listening);
    }

    #[test]
    fn long_text_is_shortened_on_a_char_boundary() {
        let mut st = TrayState::idle();
        st.apply(&json!({"type": "transcript", "text": "é".repeat(60)}));
        assert!(st.status.ends_with("..."));
        assert_eq!(st.status.chars().count(), "Says: ".len() + 34 + 3);
    }

    #[test]
    fn quoting_escapes_dialog_text() {
        assert_eq!(
            applescript_quote(r#"say "hi" \ bye"#),
            r#""say \"hi\" \\ bye""#
        );
        assert_eq!(powershell_quote("it's"), "'it''s'");
    }

    #[test]
    fn menu_bar_icon_is_the_pointer_cut_by_the_waterline() {
        let px = icon_rgba();
        let alpha = |x: u32, y: u32| px[((y * ICON_PX + x) * 4 + 3) as usize];
        let row = |y: u32| (0..ICON_PX).map(|x| alpha(x, y) as u32).sum::<u32>();
        // The waterline at y 56..66 lands on rows 15 and 16 with 32 px.
        assert!(row(15) == 0 || row(16) == 0, "no gap at the waterline");
        assert!(row(6) > 0 && row(24) > 0, "both halves are drawn");
        assert_eq!(alpha(ICON_PX - 1, 0), 0, "the corner stays clear");
    }
}
