//! Lowers model actions into primitive input operations for a platform backend.

use crate::action::{Action, GridPoint, KeyCombo, MouseButton};
use crate::frame::MonitorInfo;

#[derive(Debug, Clone, PartialEq)]
pub enum InputOp {
    MoveTo(i32, i32),
    Click(MouseButton, u8),
    Down(MouseButton),
    Up(MouseButton),
    Text(String),
    Keys(KeyCombo),
    Scroll { dx: i32, dy: i32 },
    SleepMs(u64),
}

/// Platform input backend. Coordinates are global logical points. Built and
/// used on the executor thread only.
pub trait InputSink {
    fn cursor(&mut self) -> Option<(i32, i32)>;
    fn apply(&mut self, op: &InputOp) -> Result<(), String>;
}

const DRAG_STEPS: i32 = 12;

pub fn lower(action: &Action, m: &MonitorInfo) -> Vec<InputOp> {
    let to = |p: GridPoint| {
        let (x, y) = p.to_screen(m);
        InputOp::MoveTo(x, y)
    };
    match action {
        Action::Click { at, button, double } => {
            vec![
                to(*at),
                InputOp::Click(*button, if *double { 2 } else { 1 }),
            ]
        }
        Action::TypeText(t) => vec![InputOp::Text(t.clone())],
        Action::PressKeys(k) => vec![InputOp::Keys(k.clone())],
        Action::Scroll { at, dx, dy } => vec![to(*at), InputOp::Scroll { dx: *dx, dy: *dy }],
        Action::MoveMouse(p) => vec![to(*p)],
        Action::Drag { from, to: dest } => {
            // Many apps ignore a jump from press to release, so move in steps.
            let (x1, y1) = from.to_screen(m);
            let (x2, y2) = dest.to_screen(m);
            let mut ops = vec![InputOp::MoveTo(x1, y1), InputOp::Down(MouseButton::Left)];
            for i in 1..=DRAG_STEPS {
                ops.push(InputOp::MoveTo(
                    x1 + (x2 - x1) * i / DRAG_STEPS,
                    y1 + (y2 - y1) * i / DRAG_STEPS,
                ));
                ops.push(InputOp::SleepMs(8));
            }
            ops.push(InputOp::Up(MouseButton::Left));
            ops
        }
        Action::Wait(ms) => vec![InputOp::SleepMs(*ms)],
        Action::Done(_) => vec![],
    }
}

/// Records every op. Used by tests and the engine benchmark.
#[derive(Debug, Default)]
pub struct RecordingSink {
    pub ops: Vec<InputOp>,
    pub cursor: (i32, i32),
    pub shared: Option<std::sync::Arc<parking_lot::Mutex<Vec<InputOp>>>>,
}

impl InputSink for RecordingSink {
    fn cursor(&mut self) -> Option<(i32, i32)> {
        Some(self.cursor)
    }

    fn apply(&mut self, op: &InputOp) -> Result<(), String> {
        if let InputOp::MoveTo(x, y) = op {
            self.cursor = (*x, *y);
        }
        if let Some(s) = &self.shared {
            s.lock().push(op.clone());
        }
        self.ops.push(op.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: MonitorInfo = MonitorInfo {
        x: 0,
        y: 0,
        width: 1000,
        height: 1000,
        scale: 1.0,
    };

    #[test]
    fn click_moves_then_clicks() {
        let ops = lower(
            &Action::Click {
                at: GridPoint { x: 250.0, y: 750.0 },
                button: MouseButton::Left,
                double: true,
            },
            &M,
        );
        assert_eq!(
            ops,
            vec![
                InputOp::MoveTo(250, 750),
                InputOp::Click(MouseButton::Left, 2)
            ]
        );
    }

    #[test]
    fn drag_is_stepped_and_ends_on_target() {
        let ops = lower(
            &Action::Drag {
                from: GridPoint { x: 0.0, y: 0.0 },
                to: GridPoint { x: 120.0, y: 240.0 },
            },
            &M,
        );
        assert_eq!(ops[1], InputOp::Down(MouseButton::Left));
        assert_eq!(ops[ops.len() - 1], InputOp::Up(MouseButton::Left));
        assert!(ops.contains(&InputOp::MoveTo(120, 240)));
    }
}
