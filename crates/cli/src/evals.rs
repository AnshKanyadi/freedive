//! Real task benchmarks: each task runs in a fresh `freedive run` process, then
//! the end state of the desktop is checked.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub name: String,
    pub request: String,
    pub timeout_s: u64,
    /// Opened before the run with `open -a`, to give every attempt the same start.
    pub setup_app: Option<String>,
    pub setup_url: Option<String>,
    pub check: Check,
}

/// Every field that is set must hold. Text matches ignore case.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Check {
    pub front_app: Option<String>,
    pub url_contains: Option<String>,
    pub finder_window: Option<String>,
}

/// What the desktop looked like after the run.
#[derive(Debug, Clone, Default)]
pub struct Observed {
    pub front_app: Option<String>,
    pub url: Option<String>,
    pub finder_window: Option<String>,
}

pub fn parse_task(name: &str, src: &str) -> Result<Task> {
    let t: toml::Table = toml::from_str(src).with_context(|| format!("parsing {name}"))?;
    let text = |tbl: &toml::Table, k: &str| tbl.get(k).and_then(|v| v.as_str()).map(String::from);
    let request = text(&t, "request").ok_or_else(|| anyhow!("{name}: missing request"))?;
    let setup = t
        .get("setup")
        .and_then(|v| v.as_table())
        .cloned()
        .unwrap_or_default();
    let check_tbl = t
        .get("check")
        .and_then(|v| v.as_table())
        .ok_or_else(|| anyhow!("{name}: missing [check]"))?;
    let check = Check {
        front_app: text(check_tbl, "front_app"),
        url_contains: text(check_tbl, "url_contains"),
        finder_window: text(check_tbl, "finder_window"),
    };
    if check == Check::default() {
        bail!("{name}: [check] sets nothing");
    }
    Ok(Task {
        name: text(&t, "name").unwrap_or_else(|| name.to_string()),
        request,
        timeout_s: t
            .get("timeout")
            .and_then(|v| v.as_integer())
            .map(|n| n.max(1) as u64)
            .unwrap_or(90),
        setup_app: text(&setup, "app"),
        setup_url: text(&setup, "url"),
        check,
    })
}

/// None when the check passes, otherwise why it failed.
pub fn check_failure(c: &Check, o: &Observed) -> Option<String> {
    let has = |got: &Option<String>, want: &str| {
        got.as_deref()
            .is_some_and(|g| g.to_lowercase().contains(&want.to_lowercase()))
    };
    if let Some(app) = &c.front_app {
        if !has(&o.front_app, app) {
            return Some(format!("front app is {:?}, wanted {app}", o.front_app));
        }
    }
    if let Some(u) = &c.url_contains {
        if !has(&o.url, u) {
            return Some(format!("url is {:?}, wanted {u}", o.url));
        }
    }
    if let Some(w) = &c.finder_window {
        if !has(&o.finder_window, w) {
            return Some(format!(
                "finder window is {:?}, wanted {w}",
                o.finder_window
            ));
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn osascript(script: &str) -> Option<String> {
    let out = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

#[cfg(target_os = "macos")]
pub fn observe(c: &Check) -> Observed {
    let front_app = osascript(
        "tell application \"System Events\" to get name of first process whose frontmost is true",
    );
    let url = c
        .url_contains
        .as_ref()
        .and_then(|_| match front_app.as_deref()? {
            "Safari" => osascript("tell application \"Safari\" to get URL of front document"),
            "Google Chrome" => osascript(
                "tell application \"Google Chrome\" to get URL of active tab of front window",
            ),
            _ => None,
        });
    let finder_window = c
        .finder_window
        .as_ref()
        .and_then(|_| osascript("tell application \"Finder\" to get name of front window"));
    Observed {
        front_app,
        url,
        finder_window,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn observe(_: &Check) -> Observed {
    Observed::default()
}

pub fn load_tasks(dir: &Path) -> Result<Vec<Task>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    files.sort();
    if files.is_empty() {
        bail!("no .toml tasks in {}", dir.display());
    }
    files
        .iter()
        .map(|p| {
            let stem = p.file_stem().unwrap_or_default().to_string_lossy();
            parse_task(&stem, &std::fs::read_to_string(p)?)
        })
        .collect()
}

pub struct EvalArgs<'a> {
    pub tasks: &'a Path,
    pub model: &'a str,
    pub runs: usize,
    pub out: Option<&'a Path>,
    pub only: Option<&'a str>,
    /// Pass --replay so later attempts can replay the first one.
    pub replay: bool,
}

pub fn run_all(a: EvalArgs) -> Result<()> {
    let mut tasks = load_tasks(a.tasks)?;
    if let Some(only) = a.only {
        tasks.retain(|t| t.name.contains(only));
    }
    let exe = std::env::current_exe()?;
    let tmp = std::env::temp_dir().join(format!("freedive-bench-{}", std::process::id()));
    std::fs::create_dir_all(&tmp)?;
    let mut out_file = match a.out {
        Some(p) => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            )
        }
        None => None,
    };
    let mut rows: Vec<Value> = Vec::new();

    'tasks: for task in &tasks {
        for run in 1..=a.runs {
            eprintln!("\n=== {} ({run}/{}) ===", task.name, a.runs);
            setup(task)?;
            let report_path = tmp.join(format!("{}-{run}.json", task.name));
            let _ = std::fs::remove_file(&report_path);
            let mut cmd = Command::new(&exe);
            cmd.args(["run", "--model", a.model, "--task", &task.request])
                .args(["--timeout", &task.timeout_s.to_string()])
                .arg("--report")
                .arg(&report_path);
            if a.replay {
                cmd.arg("--replay");
            }
            let status = cmd.status()?;
            let report: Value = std::fs::read_to_string(&report_path)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null);
            // Let the last action's effect land before looking.
            std::thread::sleep(Duration::from_millis(500));
            let observed = observe(&task.check);
            let failure = if report.is_null() {
                Some(format!("run failed ({status})"))
            } else if report["done"].is_null() {
                Some(if report["timed_out"] == true {
                    "timed out".into()
                } else {
                    "ended without done".into()
                })
            } else {
                check_failure(&task.check, &observed)
            };
            if failure.is_some() {
                // A run that did not pass must never be replayed.
                if let Some(p) = report["learned"].as_str() {
                    let _ = std::fs::remove_file(p);
                }
            }
            let row = json!({
                "task": task.name,
                "model": a.model,
                "run": run,
                "ok": failure.is_none(),
                "why": failure,
                "observed": { "front_app": observed.front_app, "url": observed.url, "finder_window": observed.finder_window },
                "report": report,
            });
            eprintln!(
                "=== {}: {} ===",
                task.name,
                failure
                    .as_deref()
                    .map_or("pass".to_string(), |f| format!("FAIL, {f}"))
            );
            if let Some(f) = out_file.as_mut() {
                use std::io::Write;
                writeln!(f, "{row}")?;
            }
            let killed = report["killed"] == true;
            rows.push(row);
            if killed {
                eprintln!("double Escape pressed, stopping the benchmark");
                break 'tasks;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&tmp);
    print!("{}", summary_table(&rows));
    Ok(())
}

fn setup(t: &Task) -> Result<()> {
    if t.setup_app.is_none() && t.setup_url.is_none() {
        return Ok(());
    }
    let mut cmd = Command::new("open");
    if let Some(app) = &t.setup_app {
        cmd.args(["-a", app]);
    }
    if let Some(url) = &t.setup_url {
        cmd.arg(url);
    }
    let st = cmd.status()?;
    if !st.success() {
        bail!("setup for {} failed", t.name);
    }
    std::thread::sleep(Duration::from_secs(2));
    Ok(())
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

/// One line per task plus a total: pass rate, median time, actions and the
/// median of each run's p50 for the stages that matter.
pub fn summary_table(rows: &[Value]) -> String {
    use std::fmt::Write;
    let mut names: Vec<&str> = rows.iter().filter_map(|r| r["task"].as_str()).collect();
    names.dedup();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n{:<22} {:>6} {:>9} {:>8} {:>12} {:>9} {:>9}",
        "task", "pass", "time s", "actions", "first act ms", "think ms", "replayed"
    );
    let line = |out: &mut String, name: &str, rs: Vec<&Value>| {
        let pass = rs.iter().filter(|r| r["ok"] == true).count();
        let col =
            |f: &dyn Fn(&Value) -> Option<f64>| median(rs.iter().filter_map(|r| f(r)).collect());
        let time = col(&|r| r["report"]["elapsed_ms"].as_f64().map(|v| v / 1000.0));
        let acts = col(&|r| r["report"]["actions"].as_f64());
        let first = col(&|r| r["report"]["stages"]["command to action"]["p50_ms"].as_f64());
        let think = col(&|r| r["report"]["stages"]["model think"]["p50_ms"].as_f64());
        let replayed = rs
            .iter()
            .filter(|r| r["report"]["replay_finished"] == true)
            .count();
        let f = |v: Option<f64>, d: usize| v.map_or("-".into(), |v| format!("{v:.d$}"));
        let _ = writeln!(
            out,
            "{:<22} {:>6} {:>9} {:>8} {:>12} {:>9} {:>9}",
            name,
            format!("{pass}/{}", rs.len()),
            f(time, 1),
            f(acts, 0),
            f(first, 0),
            f(think, 0),
            format!("{replayed}/{}", rs.len())
        );
    };
    for name in &names {
        line(
            &mut out,
            name,
            rows.iter().filter(|r| r["task"] == *name).collect(),
        );
    }
    line(&mut out, "all", rows.iter().collect());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK: &str = r#"
        request = "Open Safari and go to example.com"
        timeout = 45
        [setup]
        app = "Safari"
        [check]
        front_app = "Safari"
        url_contains = "example.com"
    "#;

    #[test]
    fn parses_a_task() {
        let t = parse_task("example", TASK).unwrap();
        assert_eq!(t.name, "example");
        assert_eq!(t.timeout_s, 45);
        assert_eq!(t.setup_app.as_deref(), Some("Safari"));
        assert_eq!(t.check.url_contains.as_deref(), Some("example.com"));
    }

    #[test]
    fn a_task_needs_a_check() {
        assert!(parse_task("x", "request = \"hi\"\n[check]\n").is_err());
        assert!(parse_task("x", "request = \"hi\"").is_err());
    }

    #[test]
    fn checks_ignore_case_and_report_why() {
        let t = parse_task("example", TASK).unwrap();
        let good = Observed {
            front_app: Some("Safari".into()),
            url: Some("https://Example.com/".into()),
            finder_window: None,
        };
        assert_eq!(check_failure(&t.check, &good), None);
        let bad = Observed {
            url: Some("https://wikipedia.org".into()),
            ..good
        };
        assert!(check_failure(&t.check, &bad).unwrap().contains("wikipedia"));
    }

    #[test]
    fn summary_takes_medians() {
        let row = |ok: bool, ms: f64| {
            json!({"task": "a", "ok": ok, "report": {"elapsed_ms": ms, "actions": 3,
                "stages": {"command to action": {"p50_ms": ms / 10.0}}}})
        };
        let t = summary_table(&[row(true, 4000.0), row(false, 8000.0), row(true, 6000.0)]);
        let a = t.lines().find(|l| l.starts_with("a ")).unwrap();
        assert!(
            a.contains("2/3") && a.contains("6.0") && a.contains("600"),
            "{a}"
        );
    }

    #[test]
    fn shipped_tasks_parse() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tasks");
        assert!(load_tasks(&dir).unwrap().len() >= 5);
    }
}
