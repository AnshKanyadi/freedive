use crate::frame::MonitorInfo;
use serde_json::Value;

/// Size of the normalized grid the model uses for coordinates.
pub const GRID: f64 = 1000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    /// The primary shortcut key: cmd on macOS, ctrl elsewhere.
    Cmd,
    Ctrl,
    Alt,
    Shift,
    /// The Windows or Super key.
    Super,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Named(NamedKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKey {
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub mods: Vec<Modifier>,
    pub key: Option<Key>,
}

impl KeyCombo {
    /// Parses things like `cmd+shift+t`, `enter`, `ctrl+alt+delete`.
    pub fn parse(s: &str) -> Result<Self, ActionError> {
        let mut mods = Vec::new();
        let mut key = None;
        for part in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
            let lower = part.to_ascii_lowercase();
            let m = match lower.as_str() {
                "cmd" | "command" | "meta" => Some(Modifier::Cmd),
                // The Windows key or Linux Super key. On macOS it is the same as cmd.
                "super" | "win" | "windows" => Some(Modifier::Super),
                "ctrl" | "control" => Some(Modifier::Ctrl),
                "alt" | "option" | "opt" => Some(Modifier::Alt),
                "shift" => Some(Modifier::Shift),
                _ => None,
            };
            if let Some(m) = m {
                if !mods.contains(&m) {
                    mods.push(m);
                }
                continue;
            }
            if key.is_some() {
                return Err(ActionError::BadKeys(s.to_string()));
            }
            key = Some(parse_key(&lower).ok_or_else(|| ActionError::BadKeys(s.to_string()))?);
        }
        if mods.is_empty() && key.is_none() {
            return Err(ActionError::BadKeys(s.to_string()));
        }
        Ok(Self { mods, key })
    }

    fn has(&self, m: Modifier) -> bool {
        self.mods.contains(&m)
    }
}

fn parse_key(s: &str) -> Option<Key> {
    let named = match s {
        "enter" | "return" => NamedKey::Enter,
        "tab" => NamedKey::Tab,
        "esc" | "escape" => NamedKey::Escape,
        "backspace" => NamedKey::Backspace,
        "delete" | "del" => NamedKey::Delete,
        "space" => NamedKey::Space,
        "up" => NamedKey::Up,
        "down" => NamedKey::Down,
        "left" => NamedKey::Left,
        "right" => NamedKey::Right,
        "home" => NamedKey::Home,
        "end" => NamedKey::End,
        "pageup" => NamedKey::PageUp,
        "pagedown" => NamedKey::PageDown,
        f if f.len() >= 2 && f.starts_with('f') => {
            let n: u8 = f[1..].parse().ok()?;
            if !(1..=20).contains(&n) {
                return None;
            }
            NamedKey::F(n)
        }
        _ => {
            let mut chars = s.chars();
            let c = chars.next()?;
            return chars.next().is_none().then_some(Key::Char(c));
        }
    };
    Some(Key::Named(named))
}

/// A point on the model's 0..1000 grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridPoint {
    pub x: f64,
    pub y: f64,
}

impl GridPoint {
    /// Maps to global logical screen coordinates on the given monitor.
    pub fn to_screen(self, m: &MonitorInfo) -> (i32, i32) {
        let x = m.x as f64 + self.x.clamp(0.0, GRID) / GRID * m.width as f64;
        let y = m.y as f64 + self.y.clamp(0.0, GRID) / GRID * m.height as f64;
        // Stay inside the monitor so a click on 1000 does not land on the next screen.
        let x = x.min((m.x + m.width as i32 - 1) as f64);
        let y = y.min((m.y + m.height as i32 - 1) as f64);
        (x.round() as i32, y.round() as i32)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Click {
        at: GridPoint,
        button: MouseButton,
        double: bool,
    },
    TypeText(String),
    PressKeys(KeyCombo),
    Scroll {
        at: GridPoint,
        dx: i32,
        dy: i32,
    },
    MoveMouse(GridPoint),
    Drag {
        from: GridPoint,
        to: GridPoint,
    },
    Wait(u64),
    Done(String),
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Action::Click { at, button, double } => {
                let kind = if *double { "double click" } else { "click" };
                let b = match button {
                    MouseButton::Left => "",
                    MouseButton::Right => " (right)",
                    MouseButton::Middle => " (middle)",
                };
                write!(f, "{kind}{b} at {:.0},{:.0}", at.x, at.y)
            }
            Action::TypeText(t) => write!(f, "type {t:?}"),
            Action::PressKeys(k) => write!(f, "press {}", k.label()),
            Action::Scroll { at, dx, dy } => {
                write!(f, "scroll {dx},{dy} at {:.0},{:.0}", at.x, at.y)
            }
            Action::MoveMouse(p) => write!(f, "move to {:.0},{:.0}", p.x, p.y),
            Action::Drag { from, to } => write!(
                f,
                "drag {:.0},{:.0} to {:.0},{:.0}",
                from.x, from.y, to.x, to.y
            ),
            Action::Wait(ms) => write!(f, "wait {ms} ms"),
            Action::Done(s) => write!(f, "done: {s}"),
        }
    }
}

impl KeyCombo {
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = self
            .mods
            .iter()
            .map(|m| {
                match m {
                    Modifier::Cmd => "cmd",
                    Modifier::Super => "super",
                    Modifier::Ctrl => "ctrl",
                    Modifier::Alt => "alt",
                    Modifier::Shift => "shift",
                }
                .to_string()
            })
            .collect();
        match &self.key {
            Some(Key::Char(c)) => parts.push(c.to_string()),
            Some(Key::Named(NamedKey::F(n))) => parts.push(format!("f{n}")),
            Some(Key::Named(n)) => parts.push(format!("{n:?}").to_ascii_lowercase()),
            None => {}
        }
        parts.join("+")
    }
}

/// An action plus what the engine needs to know about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub action: Action,
    /// The model flagged this as having consequences (send, delete, buy).
    pub sensitive: bool,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ActionError {
    #[error("unknown tool `{0}`")]
    UnknownTool(String),
    #[error("missing or invalid argument `{0}`")]
    BadArg(&'static str),
    #[error("cannot parse key combo `{0}`")]
    BadKeys(String),
}

fn num(args: &Value, k: &'static str) -> Result<f64, ActionError> {
    args.get(k)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or(ActionError::BadArg(k))
}

fn point(args: &Value, kx: &'static str, ky: &'static str) -> Result<GridPoint, ActionError> {
    Ok(GridPoint {
        x: num(args, kx)?,
        y: num(args, ky)?,
    })
}

fn string(args: &Value, k: &'static str) -> Result<String, ActionError> {
    args.get(k)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(ActionError::BadArg(k))
}

impl Command {
    pub fn from_tool_call(name: &str, args: &Value) -> Result<Self, ActionError> {
        let sensitive = args
            .get("sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let action = match name {
            "click" => {
                let button = match args.get("button").and_then(Value::as_str) {
                    None | Some("left") => MouseButton::Left,
                    Some("right") => MouseButton::Right,
                    Some("middle") => MouseButton::Middle,
                    Some(_) => return Err(ActionError::BadArg("button")),
                };
                Action::Click {
                    at: point(args, "x", "y")?,
                    button,
                    double: args.get("double").and_then(Value::as_bool).unwrap_or(false),
                }
            }
            "type_text" => Action::TypeText(string(args, "text")?),
            "press_keys" => Action::PressKeys(KeyCombo::parse(&string(args, "keys")?)?),
            "scroll" => Action::Scroll {
                at: point(args, "x", "y")?,
                dx: ticks(args, "dx"),
                dy: ticks(args, "dy"),
            },
            "move_mouse" => Action::MoveMouse(point(args, "x", "y")?),
            "drag" => Action::Drag {
                from: point(args, "x1", "y1")?,
                to: point(args, "x2", "y2")?,
            },
            "wait" => Action::Wait((num(args, "ms")? as u64).min(5000)),
            "done" => Action::Done(string(args, "summary").unwrap_or_default()),
            other => return Err(ActionError::UnknownTool(other.to_string())),
        };
        Ok(Self { action, sensitive })
    }
}

/// Local rules that make an action wait for the user, whatever the model says.
#[derive(Debug, Clone)]
pub struct RiskPolicy {
    pub deny_combos: Vec<KeyCombo>,
}

impl Default for RiskPolicy {
    fn default() -> Self {
        let combos = [
            "cmd+q",
            "cmd+delete",
            "cmd+backspace",
            "cmd+shift+delete",
            "cmd+shift+backspace",
            "ctrl+alt+delete",
            "alt+f4",
        ];
        Self {
            deny_combos: combos.iter().map(|c| KeyCombo::parse(c).unwrap()).collect(),
        }
    }
}

impl RiskPolicy {
    pub fn needs_confirmation(&self, cmd: &Command) -> bool {
        if cmd.sensitive {
            return true;
        }
        match &cmd.action {
            Action::PressKeys(k) => self.deny_combos.iter().any(|d| same_combo(d, k)),
            _ => false,
        }
    }
}

fn same_combo(a: &KeyCombo, b: &KeyCombo) -> bool {
    let key_eq = match (&a.key, &b.key) {
        (Some(Key::Named(NamedKey::Delete)), Some(Key::Named(NamedKey::Backspace)))
        | (Some(Key::Named(NamedKey::Backspace)), Some(Key::Named(NamedKey::Delete))) => true,
        (Some(Key::Char(x)), Some(Key::Char(y))) => x.eq_ignore_ascii_case(y),
        (x, y) => x == y,
    };
    key_eq && a.mods.len() == b.mods.len() && a.mods.iter().all(|m| b.has(*m))
}

/// Most wheel ticks one scroll may send. Models sometimes ask for hundreds,
/// meaning pixels, which jumps a page to its end.
pub const MAX_SCROLL_TICKS: i32 = 15;

fn ticks(args: &Value, key: &str) -> i32 {
    let t = args.get(key).and_then(Value::as_f64).unwrap_or(0.0) as i32;
    t.clamp(-MAX_SCROLL_TICKS, MAX_SCROLL_TICKS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn huge_scrolls_are_capped() {
        let c = Command::from_tool_call("scroll", &json!({"x": 1, "y": 1, "dy": 400, "dx": -90}))
            .unwrap();
        assert!(matches!(
            c.action,
            Action::Scroll {
                dx: -15,
                dy: 15,
                ..
            }
        ));
    }

    #[test]
    fn parses_combos() {
        let k = KeyCombo::parse("Cmd+Shift+T").unwrap();
        assert_eq!(k.mods, vec![Modifier::Cmd, Modifier::Shift]);
        let w = KeyCombo::parse("win").unwrap();
        assert_eq!((w.mods, w.key), (vec![Modifier::Super], None));
        assert_eq!(k.key, Some(Key::Char('t')));
        assert_eq!(
            KeyCombo::parse("enter").unwrap().key,
            Some(Key::Named(NamedKey::Enter))
        );
        assert_eq!(
            KeyCombo::parse("f12").unwrap().key,
            Some(Key::Named(NamedKey::F(12)))
        );
        assert!(KeyCombo::parse("cmd+a+b").is_err());
        assert!(KeyCombo::parse("hyper+x").is_err());
        assert!(KeyCombo::parse("").is_err());
    }

    #[test]
    fn maps_grid_to_screen() {
        let m = MonitorInfo {
            x: 100,
            y: 0,
            width: 1000,
            height: 500,
            scale: 2.0,
        };
        assert_eq!(GridPoint { x: 0.0, y: 0.0 }.to_screen(&m), (100, 0));
        assert_eq!(GridPoint { x: 500.0, y: 500.0 }.to_screen(&m), (600, 250));
        assert_eq!(
            GridPoint {
                x: 1000.0,
                y: 1000.0
            }
            .to_screen(&m),
            (1099, 499)
        );
        assert_eq!(GridPoint { x: -5.0, y: 2000.0 }.to_screen(&m), (100, 499));
    }

    #[test]
    fn builds_commands_from_tool_calls() {
        let c =
            Command::from_tool_call("click", &json!({"x": 10, "y": 20, "double": true})).unwrap();
        assert_eq!(
            c.action,
            Action::Click {
                at: GridPoint { x: 10.0, y: 20.0 },
                button: MouseButton::Left,
                double: true
            }
        );
        assert!(!c.sensitive);

        let c = Command::from_tool_call("press_keys", &json!({"keys": "enter", "sensitive": true}))
            .unwrap();
        assert!(c.sensitive);

        assert_eq!(
            Command::from_tool_call("click", &json!({"x": 1})),
            Err(ActionError::BadArg("y"))
        );
        assert_eq!(
            Command::from_tool_call("rm_rf", &json!({})),
            Err(ActionError::UnknownTool("rm_rf".into()))
        );
        let w = Command::from_tool_call("wait", &json!({"ms": 99999})).unwrap();
        assert_eq!(w.action, Action::Wait(5000));
    }

    #[test]
    fn policy_flags_dangerous_combos() {
        let p = RiskPolicy::default();
        let q = Command::from_tool_call("press_keys", &json!({"keys": "cmd+Q"})).unwrap();
        assert!(p.needs_confirmation(&q));
        let del = Command::from_tool_call("press_keys", &json!({"keys": "cmd+delete"})).unwrap();
        assert!(p.needs_confirmation(&del));
        let copy = Command::from_tool_call("press_keys", &json!({"keys": "cmd+c"})).unwrap();
        assert!(!p.needs_confirmation(&copy));
        let quit_all =
            Command::from_tool_call("press_keys", &json!({"keys": "cmd+shift+q"})).unwrap();
        assert!(!p.needs_confirmation(&quit_all));
    }
}
