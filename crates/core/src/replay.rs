//! Replaying a task that worked before, without the model.
//!
//! A trace stores, per step, the tool call, a coarse fingerprint of the screen
//! it acted on and which cells changed after it. Replay runs a step only when
//! the screen looks the same as when it was recorded, and keeps going only
//! when the step changed the same part of the screen. Both checks are on
//! pixels, so they work in any app.

use crate::action::{Action, Command, GRID};
use crate::frame::{Frame, Rect};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Fingerprint width in cells. Rows follow the aspect ratio. At 1440p a cell
/// is 80 px, big enough to ignore noise and small enough to see a dialog.
pub const COLS: u32 = 32;
/// Per channel difference of a cell's mean colour that counts as changed.
const CELL_TOLERANCE: u8 = 16;
/// Share of cells that may differ from the recording before a step (clocks,
/// notifications, a different page in the background).
const GLOBAL_TOLERANCE: f32 = 0.15;
/// Cells around a pointer target that must match, as a radius in cells.
const TARGET_RADIUS: i32 = 2;
/// Of the cells a step changed when recorded, the share that must change again.
const MIN_OVERLAP: f32 = 0.3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub cols: u32,
    pub rows: u32,
    /// Mean RGB per cell, row major.
    pub cells: Vec<[u8; 3]>,
    /// Cells under a privacy mask, never compared.
    pub masked: Vec<bool>,
}

impl Fingerprint {
    pub fn of(frame: &Frame) -> Self {
        let cols = COLS.min(frame.width.max(1));
        let rows = ((frame.height as u64 * cols as u64) / frame.width.max(1) as u64).max(1) as u32;
        let (w, h) = (frame.width as usize, frame.height as usize);
        let mut cells = Vec::with_capacity((cols * rows) as usize);
        let mut masked = Vec::with_capacity((cols * rows) as usize);
        // Sampling every 4th pixel each way is plenty for a mean and keeps
        // this well under a millisecond at 1440p.
        const STEP: usize = 4;
        for r in 0..rows as usize {
            let (y0, y1) = (r * h / rows as usize, (r + 1) * h / rows as usize);
            for c in 0..cols as usize {
                let (x0, x1) = (c * w / cols as usize, (c + 1) * w / cols as usize);
                let mut sum = [0u64; 3];
                let mut n = 0u64;
                for y in (y0..y1).step_by(STEP) {
                    let row = &frame.pixels[y * w * 4..(y + 1) * w * 4];
                    for x in (x0..x1).step_by(STEP) {
                        let p = &row[x * 4..x * 4 + 3];
                        sum[0] += p[0] as u64;
                        sum[1] += p[1] as u64;
                        sum[2] += p[2] as u64;
                        n += 1;
                    }
                }
                let n = n.max(1);
                cells.push([(sum[0] / n) as u8, (sum[1] / n) as u8, (sum[2] / n) as u8]);
                let cell = Rect::new(x0 as i32, y0 as i32, (x1 - x0) as u32, (y1 - y0) as u32);
                masked.push(frame.masks.iter().any(|m| m.clip(&cell).is_some()));
            }
        }
        Self {
            cols,
            rows,
            cells,
            masked,
        }
    }

    pub fn same_shape(&self, o: &Self) -> bool {
        self.cols == o.cols && self.rows == o.rows && self.cells.len() == o.cells.len()
    }

    /// Cells that differ, skipping cells masked in either.
    pub fn changed(&self, o: &Self) -> Vec<u32> {
        if !self.same_shape(o) {
            return (0..self.cells.len() as u32).collect();
        }
        (0..self.cells.len())
            .filter(|&i| !self.masked[i] && !o.masked.get(i).copied().unwrap_or(false))
            .filter(|&i| {
                let (a, b) = (self.cells[i], o.cells[i]);
                (0..3).any(|k| a[k].abs_diff(b[k]) > CELL_TOLERANCE)
            })
            .map(|i| i as u32)
            .collect()
    }

    fn cell_at(&self, gx: f64, gy: f64) -> (i32, i32) {
        let c = (gx / GRID * self.cols as f64).floor() as i32;
        let r = (gy / GRID * self.rows as f64).floor() as i32;
        (
            c.clamp(0, self.cols as i32 - 1),
            r.clamp(0, self.rows as i32 - 1),
        )
    }

    fn to_json(&self) -> Value {
        let mut bytes = Vec::with_capacity(self.cells.len() * 3);
        for c in &self.cells {
            bytes.extend_from_slice(c);
        }
        let masked: Vec<usize> = (0..self.masked.len()).filter(|&i| self.masked[i]).collect();
        json!({ "cols": self.cols, "rows": self.rows, "rgb": hex(&bytes), "masked": masked })
    }

    fn from_json(v: &Value) -> Option<Self> {
        let cols = v.get("cols")?.as_u64()? as u32;
        let rows = v.get("rows")?.as_u64()? as u32;
        let bytes = unhex(v.get("rgb")?.as_str()?)?;
        if bytes.len() != (cols * rows * 3) as usize {
            return None;
        }
        let cells = bytes.chunks(3).map(|c| [c[0], c[1], c[2]]).collect();
        let mut masked = vec![false; (cols * rows) as usize];
        for i in v.get("masked")?.as_array()? {
            *masked.get_mut(i.as_u64()? as usize)? = true;
        }
        Some(Self {
            cols,
            rows,
            cells,
            masked,
        })
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub tool: String,
    pub args: Value,
    pub before: Fingerprint,
    /// Cells that changed between the frame acted on and the next one.
    pub changed: Vec<u32>,
}

impl Step {
    /// Where a pointer action lands, in model grid units.
    fn target(&self) -> Option<(f64, f64)> {
        match Command::from_tool_call(&self.tool, &self.args).ok()?.action {
            Action::Click { at, .. } | Action::Scroll { at, .. } | Action::MoveMouse(at) => {
                Some((at.x, at.y))
            }
            Action::Drag { from, .. } => Some((from.x, from.y)),
            _ => None,
        }
    }

    fn is_keys(&self) -> bool {
        self.tool == "press_keys"
    }

    /// Whether the screen now looks like it did when this step was recorded.
    /// The first step may be a shortcut that works from anywhere (a launcher,
    /// a new tab), so for it only pointer targets are checked.
    pub fn precondition(&self, now: &Fingerprint, first: bool) -> Result<(), String> {
        if !self.before.same_shape(now) {
            return Err("the screen size is different from the recording".into());
        }
        let diff = self.before.changed(now);
        if let Some((gx, gy)) = self.target() {
            let (tc, tr) = self.before.cell_at(gx, gy);
            let near = diff
                .iter()
                .filter(|&&i| {
                    let (c, r) = ((i % now.cols) as i32, (i / now.cols) as i32);
                    (c - tc).abs() <= TARGET_RADIUS && (r - tr).abs() <= TARGET_RADIUS
                })
                .count();
            if near > 1 {
                return Err("the area the step points at looks different".into());
            }
        }
        if first && self.is_keys() {
            return Ok(());
        }
        let share = diff.len() as f32 / now.cells.len().max(1) as f32;
        if share > GLOBAL_TOLERANCE {
            return Err(format!(
                "{:.0}% of the screen looks different",
                share * 100.0
            ));
        }
        Ok(())
    }

    /// Whether the step changed the screen where it did when recorded, given
    /// the cells that changed this time.
    pub fn postcondition(&self, now: &[u32]) -> Result<(), String> {
        if self.changed.is_empty() {
            return Ok(());
        }
        if now.is_empty() {
            return Err("nothing on the screen changed".into());
        }
        let hit = self.changed.iter().filter(|c| now.contains(c)).count();
        if (hit as f32) < MIN_OVERLAP * self.changed.len() as f32 {
            return Err("the screen changed in a different place".into());
        }
        Ok(())
    }

    fn to_json(&self) -> Value {
        json!({ "tool": self.tool, "args": self.args, "before": self.before.to_json(), "changed": self.changed })
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            tool: v.get("tool")?.as_str()?.to_string(),
            args: v.get("args")?.clone(),
            before: Fingerprint::from_json(v.get("before")?)?,
            changed: v
                .get("changed")?
                .as_array()?
                .iter()
                .map(|c| c.as_u64().map(|c| c as u32))
                .collect::<Option<_>>()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Trace {
    pub request: String,
    pub steps: Vec<Step>,
}

impl Trace {
    pub fn to_json(&self) -> Value {
        json!({
            "version": 1,
            "request": self.request,
            "steps": self.steps.iter().map(Step::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        if v.get("version")?.as_u64()? != 1 {
            return None;
        }
        Some(Self {
            request: v.get("request")?.as_str()?.to_string(),
            steps: v
                .get("steps")?
                .as_array()?
                .iter()
                .map(Step::from_json)
                .collect::<Option<_>>()?,
        })
    }
}

/// Requests that differ only in case, spacing or a trailing full stop share a trace.
pub fn normalize(request: &str) -> String {
    request
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['.', '!'])
        .to_lowercase()
}

/// FNV-1a, stable across builds and platforms, unlike the std hasher.
fn key(request: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in normalize(request).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// One JSON file per request in a folder.
#[derive(Debug, Clone)]
pub struct TraceStore {
    dir: PathBuf,
}

impl TraceStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn path(&self, request: &str) -> PathBuf {
        self.dir.join(format!("{}.json", key(request)))
    }

    pub fn load(&self, request: &str) -> Option<Trace> {
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(self.path(request)).ok()?).ok()?;
        let t = Trace::from_json(&v)?;
        // A hash collision must not replay someone else's task.
        (normalize(&t.request) == normalize(request)).then_some(t)
    }

    pub fn save(&self, trace: &Trace) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path(&trace.request);
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, trace.to_json().to_string())?;
        std::fs::rename(&tmp, &path)?;
        Ok(path)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::solid_frame;
    use std::sync::Arc;

    fn frame_with_box(x: u32, y: u32, size: u32) -> Frame {
        let mut f = solid_frame(640, 360, 40);
        let px = Arc::make_mut(&mut f.pixels);
        for yy in y..(y + size).min(360) {
            for xx in x..(x + size).min(640) {
                let i = ((yy * 640 + xx) * 4) as usize;
                px[i..i + 3].copy_from_slice(&[250, 250, 250]);
            }
        }
        f
    }

    fn click(x: f64, y: f64) -> (String, Value) {
        ("click".into(), json!({"x": x, "y": y}))
    }

    #[test]
    fn fingerprint_follows_aspect_and_sees_boxes() {
        let a = Fingerprint::of(&solid_frame(640, 360, 40));
        assert_eq!((a.cols, a.rows), (32, 18));
        let b = Fingerprint::of(&frame_with_box(0, 0, 40));
        // A 40 px box covers two cells each way at 20 px per cell.
        assert_eq!(a.changed(&b), vec![0, 1, 32, 33]);
        assert!(a.changed(&a).is_empty());
    }

    #[test]
    fn masked_cells_are_ignored() {
        let mut f = frame_with_box(0, 0, 40);
        f.masks = Arc::new(vec![Rect::new(0, 0, 40, 40)]);
        let a = Fingerprint::of(&solid_frame(640, 360, 40));
        assert!(a.changed(&Fingerprint::of(&f)).is_empty());
    }

    #[test]
    fn precondition_checks_the_target_and_the_whole_screen() {
        let (tool, args) = click(100.0, 100.0);
        let step = Step {
            tool,
            args,
            before: Fingerprint::of(&solid_frame(640, 360, 40)),
            changed: vec![],
        };
        assert!(step.precondition(&step.before, false).is_ok());
        // Something new right where the click lands (64, 36 in pixels).
        let near = Fingerprint::of(&frame_with_box(40, 20, 60));
        assert!(step
            .precondition(&near, false)
            .unwrap_err()
            .contains("points at"));
        // Something small far away is fine.
        let far = Fingerprint::of(&frame_with_box(500, 300, 40));
        assert!(step.precondition(&far, false).is_ok());
        // Half the screen different is not.
        let big = Fingerprint::of(&frame_with_box(320, 0, 400));
        assert!(step
            .precondition(&big, false)
            .unwrap_err()
            .contains("% of the screen"));
    }

    #[test]
    fn a_leading_shortcut_runs_from_any_screen() {
        let step = Step {
            tool: "press_keys".into(),
            args: json!({"keys": "cmd+space"}),
            before: Fingerprint::of(&solid_frame(640, 360, 40)),
            changed: vec![],
        };
        let other = Fingerprint::of(&solid_frame(640, 360, 200));
        assert!(step.precondition(&other, true).is_ok());
        assert!(step.precondition(&other, false).is_err());
        let resized = Fingerprint::of(&solid_frame(320, 240, 40));
        assert!(step.precondition(&resized, true).is_err());
    }

    #[test]
    fn postcondition_wants_change_in_the_same_place() {
        let before = Fingerprint::of(&solid_frame(640, 360, 40));
        let here = Fingerprint::of(&frame_with_box(0, 0, 40));
        let there = Fingerprint::of(&frame_with_box(500, 300, 40));
        let (tool, args) = click(10.0, 10.0);
        let step = Step {
            tool,
            args,
            before: before.clone(),
            changed: before.changed(&here),
        };
        assert!(step.postcondition(&before.changed(&here)).is_ok());
        assert!(step.postcondition(&[]).unwrap_err().contains("nothing"));
        assert!(step
            .postcondition(&before.changed(&there))
            .unwrap_err()
            .contains("different place"));
    }

    #[test]
    fn traces_roundtrip_through_the_store() {
        let dir = std::env::temp_dir().join(format!("freedive-trace-{}", std::process::id()));
        let store = TraceStore::new(&dir);
        let mut masked_frame = frame_with_box(0, 0, 40);
        masked_frame.masks = Arc::new(vec![Rect::new(600, 300, 40, 60)]);
        let (tool, args) = click(1.0, 2.0);
        let t = Trace {
            request: "Open  Safari.".into(),
            steps: vec![Step {
                tool,
                args,
                before: Fingerprint::of(&masked_frame),
                changed: vec![3, 4],
            }],
        };
        store.save(&t).unwrap();
        assert_eq!(store.load("open safari"), Some(t));
        assert_eq!(store.load("open chrome"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn requests_normalize() {
        assert_eq!(normalize("  Open   Safari. "), "open safari");
        assert_eq!(key("Open Safari"), key("open safari!"));
    }
}
