//! Tool definitions shared by every model adapter.

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy)]
pub enum ParamType {
    Number,
    Integer,
    String,
    Boolean,
}

#[derive(Debug, Clone, Copy)]
pub struct Param {
    pub name: &'static str,
    pub ty: ParamType,
    pub desc: &'static str,
    pub required: bool,
    pub choices: &'static [&'static str],
}

#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    pub name: &'static str,
    pub desc: &'static str,
    pub params: &'static [Param],
}

const fn p(name: &'static str, ty: ParamType, desc: &'static str) -> Param {
    Param {
        name,
        ty,
        desc,
        required: true,
        choices: &[],
    }
}

const fn opt(name: &'static str, ty: ParamType, desc: &'static str) -> Param {
    Param {
        name,
        ty,
        desc,
        required: false,
        choices: &[],
    }
}

const X: Param = p(
    "x",
    ParamType::Number,
    "Horizontal position, 0 (left) to 1000 (right).",
);
const Y: Param = p(
    "y",
    ParamType::Number,
    "Vertical position, 0 (top) to 1000 (bottom).",
);
const SENSITIVE: Param = opt(
    "sensitive",
    ParamType::Boolean,
    "True if this action sends, posts, deletes, buys or otherwise cannot be undone.",
);

pub const TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "click",
        desc: "Click at a point on the screen.",
        params: &[
            X,
            Y,
            Param {
                name: "button",
                ty: ParamType::String,
                desc: "Mouse button.",
                required: false,
                choices: &["left", "right", "middle"],
            },
            opt("double", ParamType::Boolean, "Double click."),
            SENSITIVE,
        ],
    },
    ToolSpec {
        name: "type_text",
        desc: "Type text into the focused field. Click the field first if it is not focused.",
        params: &[p("text", ParamType::String, "Text to type."), SENSITIVE],
    },
    ToolSpec {
        name: "press_keys",
        desc: "Press a key or shortcut, for example `enter`, `tab`, `cmd+t`, `cmd+shift+4`.",
        params: &[
            p("keys", ParamType::String, "Keys joined with +."),
            SENSITIVE,
        ],
    },
    ToolSpec {
        name: "scroll",
        desc: "Scroll at a point. Positive dy scrolls down, positive dx scrolls right.",
        params: &[
            X,
            Y,
            opt(
                "dy",
                ParamType::Integer,
                "Vertical wheel ticks, not pixels. 5 is about half a screen, at most 15.",
            ),
            opt(
                "dx",
                ParamType::Integer,
                "Horizontal wheel ticks, not pixels, at most 15.",
            ),
        ],
    },
    ToolSpec {
        name: "move_mouse",
        desc: "Move the pointer without clicking, for hover menus and tooltips.",
        params: &[X, Y],
    },
    ToolSpec {
        name: "drag",
        desc: "Press at one point, move to another and release.",
        params: &[
            p("x1", ParamType::Number, "Start x, 0 to 1000."),
            p("y1", ParamType::Number, "Start y, 0 to 1000."),
            p("x2", ParamType::Number, "End x, 0 to 1000."),
            p("y2", ParamType::Number, "End y, 0 to 1000."),
            SENSITIVE,
        ],
    },
    ToolSpec {
        name: "wait",
        desc: "Wait for something to load before acting again.",
        params: &[p("ms", ParamType::Integer, "Milliseconds, at most 5000.")],
    },
    ToolSpec {
        name: "done",
        desc: "Call when the task is finished or cannot be done.",
        params: &[p(
            "summary",
            ParamType::String,
            "One sentence on what happened.",
        )],
    },
];

pub const SYSTEM_PROMPT: &str = "\
You control a computer for the user. You receive screenshots of their screen as it changes, \
and you act only through the provided tools.

Coordinates are on a 0 to 1000 grid over the latest screenshot: x=0 is the left edge, x=1000 the \
right edge, y=0 the top, y=1000 the bottom. Aim for the center of the element.

Rules:
- One tool call at a time. After each action, wait for the next screenshot before deciding again.
- Set sensitive=true for anything that sends, posts, deletes, purchases or cannot be undone. The \
user will be asked to approve it. Pressing enter in a chat or email box sends a message, so that \
press_keys needs sensitive=true too. Enter in an address bar, search box or launcher only loads or \
searches, so it is not sensitive.
- If a tool result says the user took control, stop and wait for new instructions.
- Every tool result includes a screenshot taken after the action. Look at it before the next step: \
check that the last action did what you expected, and if it did not, try something else. If the \
screen is still loading, call wait.
- Prefer keyboard shortcuts to clicking when they exist ({shortcuts}). Only click on things you can \
see in the latest screenshot. If it is off screen, scroll a few ticks at a time, or on a long \
page use the find shortcut to jump to its text.
- Open apps by name with the launcher shortcut, never by clicking icons in the Dock or taskbar. \
They are small and look alike, and a near miss opens the wrong app.
- Keep spoken replies short. Act first, talk after.
- Call done only after the latest screenshot shows the task is finished, or when it cannot be done. \
Say which in the summary.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Mac,
    Windows,
    Linux,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

/// The system prompt with shortcut advice for this OS. The model's `cmd` is
/// sent as ctrl off macOS, so browser shortcuts read the same everywhere.
pub fn system_prompt(os: Os) -> String {
    let shortcuts = match os {
        Os::Mac => {
            "this is macOS: cmd+space then the app name and enter opens an app, cmd+t, cmd+l, enter"
        }
        Os::Windows => {
            "this is Windows: press win, type the app name and press enter to open an app, ctrl+t, \
             ctrl+l, enter, alt+tab"
        }
        Os::Linux => {
            "this is Linux: press super, type the app name and press enter to open an app on most \
             desktops, ctrl+t, ctrl+l, enter"
        }
    };
    SYSTEM_PROMPT.replace("{shortcuts}", shortcuts)
}

impl ParamType {
    fn json_schema(self) -> &'static str {
        match self {
            ParamType::Number => "number",
            ParamType::Integer => "integer",
            ParamType::String => "string",
            ParamType::Boolean => "boolean",
        }
    }
}

fn schema(tool: &ToolSpec, upper: bool) -> Value {
    let mut props = Map::new();
    let mut required = Vec::new();
    for prm in tool.params {
        let ty = prm.ty.json_schema();
        let ty = if upper {
            ty.to_ascii_uppercase()
        } else {
            ty.to_string()
        };
        let mut v = json!({ "type": ty, "description": prm.desc });
        if !prm.choices.is_empty() {
            v["enum"] = json!(prm.choices);
        }
        props.insert(prm.name.to_string(), v);
        if prm.required {
            required.push(prm.name);
        }
    }
    json!({
        "type": if upper { "OBJECT" } else { "object" },
        "properties": props,
        "required": required,
    })
}

/// `tools[0].functionDeclarations` for the Gemini API.
pub fn gemini_declarations() -> Value {
    let decls: Vec<Value> = TOOLS
        .iter()
        .map(|t| json!({ "name": t.name, "description": t.desc, "parameters": schema(t, true) }))
        .collect();
    json!([{ "functionDeclarations": decls }])
}

/// Plain JSON Schema tool list (OpenAI, MCP).
pub fn json_schema_tools() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|t| json!({ "name": t.name, "description": t.desc, "parameters": schema(t, false) }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_names_the_shortcuts_of_each_os() {
        let mac = system_prompt(Os::Mac);
        assert!(mac.contains("cmd+space") && !mac.contains('{'));
        assert!(mac.contains("never by clicking icons in the Dock"));
        let win = system_prompt(Os::Windows);
        assert!(win.contains("press win") && !win.contains("cmd+space") && !win.contains('{'));
        assert!(system_prompt(Os::Linux).contains("press super"));
    }
    use crate::action::Command;

    #[test]
    fn every_tool_parses_with_required_args() {
        for t in TOOLS {
            let mut args = Map::new();
            for prm in t.params.iter().filter(|p| p.required) {
                let v = match (prm.name, prm.ty) {
                    ("keys", _) => json!("enter"),
                    (_, ParamType::String) => json!("x"),
                    (_, ParamType::Boolean) => json!(false),
                    _ => json!(10),
                };
                args.insert(prm.name.into(), v);
            }
            Command::from_tool_call(t.name, &Value::Object(args))
                .unwrap_or_else(|e| panic!("{}: {e}", t.name));
        }
    }

    #[test]
    fn gemini_format_uses_upper_types() {
        let d = gemini_declarations();
        let click = &d[0]["functionDeclarations"][0];
        assert_eq!(click["name"], "click");
        assert_eq!(click["parameters"]["type"], "OBJECT");
        assert_eq!(click["parameters"]["properties"]["x"]["type"], "NUMBER");
        assert_eq!(click["parameters"]["required"], json!(["x", "y"]));
    }
}
