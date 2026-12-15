//! Wires capture, pacing, encoding, the model and input execution together.

use crate::action::{Action, Command, RiskPolicy};
use crate::action::{Key, MouseButton, NamedKey};
use crate::diff::TileDiffer;
use crate::encode::{EncodeConfig, FrameEncoder};
use crate::frame::{Frame, MonitorInfo, Rect};
use crate::input::{lower, InputOp, InputSink};
use crate::kill::KillSignal;
use crate::latest::Latest;
use crate::metrics::{Metrics, Stage};
use crate::pacer::{Decision, Pacer, PacerConfig};
use crate::protocol::{Downlink, Uplink};
use crate::replay::{Fingerprint, Step, Trace, TraceStore};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// Raw pixels from a platform capture backend, tightly packed RGBA8.
pub struct Captured {
    pub width: u32,
    pub height: u32,
    /// Returning the same `Arc` as last time means "nothing new" and is nearly free to diff.
    pub pixels: Arc<Vec<u8>>,
}

/// Platform capture backend. Built and used on the capture thread only, so it
/// does not need to be `Send` (macOS capture objects are not).
pub trait ScreenSource {
    fn monitor(&self) -> MonitorInfo;
    fn grab(&mut self) -> Result<Captured, String>;
    /// True if `grab` blocks until the next frame on its own (push based capture).
    fn self_paced(&self) -> bool {
        false
    }
    /// Regions to black out, in global logical coordinates.
    fn private_rects(&mut self) -> Vec<Rect> {
        Vec::new()
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub capture_hz: u32,
    pub tile: u32,
    pub pacer: PacerConfig,
    pub encode: EncodeConfig,
    pub policy: RiskPolicy,
    /// Cursor drift that counts as the user grabbing the mouse.
    pub override_px: i32,
    pub override_pause: Duration,
    pub confirm_timeout: Duration,
    /// Longest an action's tool result waits for a frame that shows its effect.
    pub result_wait: Duration,
    /// Ends the session from outside, for example on a double Escape.
    pub kill: Option<Arc<KillSignal>>,
    /// Where typed requests that finish are saved, and replayed from next time.
    pub traces: Option<TraceStore>,
    /// Share of tiles changing that keeps replay waiting for the screen to
    /// settle. Small enough to wait for a page, big enough to ignore a caret.
    pub replay_settle_change: f32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            capture_hz: 30,
            tile: 32,
            pacer: PacerConfig::default(),
            encode: EncodeConfig::default(),
            policy: RiskPolicy::default(),
            override_px: 4,
            override_pause: Duration::from_secs(3),
            confirm_timeout: Duration::from_secs(60),
            result_wait: Duration::from_secs(3),
            kill: None,
            traces: None,
            replay_settle_change: 0.005,
        }
    }
}

#[derive(Debug)]
pub enum UserInput {
    Text(String),
    /// 20 ms of 16 kHz mono microphone audio, only while the user speaks.
    Audio(Vec<i16>),
    /// The user stopped talking.
    AudioEnd,
    Stop,
}

#[derive(Debug)]
pub enum EngineEvent {
    Ready,
    Transcript(String),
    /// What the model heard the user say.
    Heard(String),
    Acted {
        action: String,
        took: Duration,
    },
    Declined(String),
    Confirm {
        action: String,
        reply: oneshot::Sender<bool>,
    },
    UserTookOver,
    TaskDone(String),
    Error(String),
    /// The kill switch ended the session.
    Killed,
    /// Speech from the model to play.
    Speech {
        pcm: Vec<i16>,
        rate: u32,
    },
    /// The model was cut off, so drop any speech not yet played.
    Interrupted,
    /// A saved run of this request was replayed. When not `finished`, the
    /// model takes over after `steps` steps, and `reason` says why.
    Replayed {
        steps: usize,
        took: Duration,
        finished: bool,
        reason: Option<String>,
    },
    /// A finished request was saved for replay.
    Learned {
        steps: usize,
        path: std::path::PathBuf,
    },
}

pub struct ModelLink {
    pub up: mpsc::Sender<Uplink>,
    pub down: mpsc::Receiver<Downlink>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub frames_captured: u64,
    pub frames_sent: u64,
    pub frames_dropped: u64,
    pub actions: u64,
}

enum ExecResult {
    Done(Duration),
    UserMoved,
    Failed(String),
}

struct Job {
    ops: Vec<InputOp>,
    reply: oneshot::Sender<ExecResult>,
}

struct Shared {
    stop: AtomicBool,
    pacer: Mutex<Pacer>,
    frames: Latest<Frame>,
    captured: AtomicU64,
    sent: AtomicU64,
    last_frame_sent: Mutex<Option<Instant>>,
    /// Capture time of the newest frame handed to the model.
    sent_captured: tokio::sync::watch::Sender<Option<Instant>>,
    /// Last time the screen changed by more than the pacer's noise floor.
    last_change: Mutex<Option<Instant>>,
    /// Last time a share of tiles above `replay_settle_change` changed.
    last_big_change: Mutex<Option<Instant>>,
    /// Newest captured frame, sent or not. Cheap to hold: the pixels are shared.
    latest: Mutex<Option<Frame>>,
    metrics: Arc<Metrics>,
}

/// Runs a session until the model disconnects or the user stops it.
///
/// The screen source and input sink are built by the given closures on their
/// own threads.
pub async fn run<S, I, MakeS, MakeI>(
    cfg: EngineConfig,
    make_source: MakeS,
    make_sink: MakeI,
    model: ModelLink,
    mut user: mpsc::Receiver<UserInput>,
    events: mpsc::Sender<EngineEvent>,
    metrics: Arc<Metrics>,
) -> Result<Stats, String>
where
    S: ScreenSource,
    I: InputSink,
    MakeS: FnOnce() -> Result<S, String> + Send + 'static,
    MakeI: FnOnce() -> Result<I, String> + Send + 'static,
{
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        pacer: Mutex::new(Pacer::new(cfg.pacer.clone())),
        frames: Latest::new(),
        captured: AtomicU64::new(0),
        sent: AtomicU64::new(0),
        last_frame_sent: Mutex::new(None),
        sent_captured: tokio::sync::watch::channel(None).0,
        last_change: Mutex::new(None),
        last_big_change: Mutex::new(None),
        latest: Mutex::new(None),
        metrics,
    });

    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<Option<MonitorInfo>, String>>();

    let capture = {
        let shared = shared.clone();
        let events = events.clone();
        let cfg = cfg.clone();
        let init = init_tx.clone();
        thread::Builder::new()
            .name("capture".into())
            .spawn(move || match make_source() {
                Ok(source) => {
                    let _ = init.send(Ok(Some(source.monitor())));
                    capture_loop(cfg, source, shared, events);
                }
                Err(e) => {
                    shared.frames.close();
                    let _ = init.send(Err(format!("screen capture: {e}")));
                }
            })
            .map_err(|e| e.to_string())?
    };

    let (exec_tx, exec_rx) = std::sync::mpsc::channel::<Job>();
    let executor = {
        let px = cfg.override_px;
        let kill = cfg.kill.clone();
        let init = init_tx;
        thread::Builder::new()
            .name("executor".into())
            .spawn(move || match make_sink() {
                Ok(sink) => {
                    let _ = init.send(Ok(None));
                    executor_loop(sink, exec_rx, px, kill);
                }
                Err(e) => {
                    let _ = init.send(Err(format!("input control: {e}")));
                }
            })
            .map_err(|e| e.to_string())?
    };

    // Wait for both threads to come up and learn which monitor we are on.
    let init = tokio::task::spawn_blocking(move || {
        let mut monitor = None;
        for _ in 0..2 {
            match init_rx.recv() {
                Ok(Ok(Some(m))) => monitor = Some(m),
                Ok(Ok(None)) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => return Err("backend thread died during startup".to_string()),
            }
        }
        monitor.ok_or_else(|| "no monitor".to_string())
    })
    .await
    .map_err(|e| e.to_string())?;
    let monitor = match init {
        Ok(m) => m,
        Err(e) => {
            shared.stop.store(true, Ordering::Release);
            drop(exec_tx);
            return Err(e);
        }
    };

    let encoder = tokio::spawn(encode_loop(
        cfg.encode.clone(),
        shared.clone(),
        model.up.clone(),
        events.clone(),
    ));

    let mut down = model.down;
    let up = model.up;
    let mut actions = 0u64;
    let mut paused_until: Option<Instant> = None;
    let mut command_at: Option<Instant> = None;
    let mut repeat = Repeat::default();
    let kill = cfg.kill.clone();
    let mut killed = false;
    let mut speaking = false;
    // The typed request in progress and the steps taken for it so far.
    let mut rec: Option<Trace> = None;

    loop {
        tokio::select! {
            _ = kill_wait(kill.as_deref()) => {
                killed = true;
                break;
            }
            msg = down.recv() => {
                let Some(msg) = msg else { break };
                match msg {
                    Downlink::Ready => { let _ = events.send(EngineEvent::Ready).await; }
                    Downlink::Transcript(t) => { let _ = events.send(EngineEvent::Transcript(t)).await; }
                    Downlink::Heard(t) => { let _ = events.send(EngineEvent::Heard(t)).await; }
                    Downlink::Error(e) => { let _ = events.send(EngineEvent::Error(e)).await; }
                    Downlink::Closed => break,
                    Downlink::TurnDone => {}
                    Downlink::Interrupted => { let _ = events.send(EngineEvent::Interrupted).await; }
                    Downlink::Audio { pcm, rate } => { let _ = events.send(EngineEvent::Speech { pcm, rate }).await; }
                    Downlink::ToolCall { id, name, args } => {
                        let received = Instant::now();
                        if let Some(sent) = *shared.last_frame_sent.lock() {
                            shared.metrics.record(Stage::Think, received - sent);
                        }
                        let ctx = ToolCtx {
                            cfg: &cfg,
                            monitor: &monitor,
                            shared: &shared,
                            exec: &exec_tx,
                            events: &events,
                        };
                        // A confirmation can wait a minute, so the kill switch has to cut in here too.
                        let outcome = tokio::select! {
                            r = handle_tool(ctx, &name, &args, &mut paused_until, &mut command_at, &mut repeat, &mut rec) => Some(r),
                            _ = kill_wait(kill.as_deref()) => None,
                        };
                        let Some((ok, message, acted)) = outcome else {
                            killed = true;
                            break;
                        };
                        actions += acted as u64;
                        if up.send(Uplink::ToolResult { id, name, ok, message }).await.is_err() {
                            break;
                        }
                    }
                }
            }
            input = user.recv() => {
                match input {
                    None | Some(UserInput::Stop) => break,
                    Some(UserInput::Audio(chunk)) => {
                        if !speaking {
                            // A spoken request has no text to save a trace under.
                            rec = None;
                            // The model should hear the request against the screen as it is now.
                            speaking = true;
                            paused_until = None;
                            shared.pacer.lock().force_next();
                        }
                        // Audio must never hold up frames or actions, so a full queue drops it.
                        let _ = up.try_send(Uplink::Audio(chunk));
                    }
                    Some(UserInput::AudioEnd) => {
                        speaking = false;
                        command_at = Some(Instant::now());
                        if up.send(Uplink::AudioEnd).await.is_err() {
                            break;
                        }
                    }
                    Some(UserInput::Text(t)) => {
                        let now = Instant::now();
                        command_at = Some(now);
                        paused_until = None;
                        // The model should read the request against the screen as it is now.
                        shared.pacer.lock().force_next();
                        fresh_frame_after(&shared, now, cfg.result_wait).await;
                        rec = cfg.traces.as_ref().map(|_| Trace { request: t.clone(), steps: Vec::new() });
                        let saved = match cfg.traces.clone() {
                            Some(store) => {
                                let req = t.clone();
                                tokio::task::spawn_blocking(move || store.load(&req)).await.ok().flatten()
                            }
                            None => None,
                        };
                        let mut text = t;
                        if let Some(trace) = saved {
                            let started = Instant::now();
                            let ctx = ToolCtx {
                                cfg: &cfg,
                                monitor: &monitor,
                                shared: &shared,
                                exec: &exec_tx,
                                events: &events,
                            };
                            let outcome = tokio::select! {
                                r = replay(ctx, &trace, &mut paused_until, &mut command_at, &mut rec, &mut actions) => Some(r),
                                _ = kill_wait(kill.as_deref()) => None,
                            };
                            let Some((done, stopped)) = outcome else {
                                killed = true;
                                break;
                            };
                            let _ = events.send(EngineEvent::Replayed {
                                steps: done.len(),
                                took: started.elapsed(),
                                finished: stopped.is_none(),
                                reason: stopped.clone(),
                            }).await;
                            match stopped {
                                None => {
                                    save_trace(&cfg, &events, &mut rec).await;
                                    let _ = events.send(EngineEvent::TaskDone(format!(
                                        "finished by replaying {} saved steps", done.len()
                                    ))).await;
                                    continue;
                                }
                                Some(reason) if !done.is_empty() => {
                                    text = format!(
                                        "{text}\n\nSteps already done for this request, replayed from an earlier run: {}. \
                                         The last one could not be confirmed ({reason}). Look at the screen and continue from where it is now.",
                                        done.join("; ")
                                    );
                                    shared.pacer.lock().force_next();
                                    fresh_frame_after(&shared, Instant::now(), cfg.result_wait).await;
                                }
                                Some(_) => {}
                            }
                        }
                        if up.send(Uplink::Text(text)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }

    if killed {
        let _ = events.send(EngineEvent::Killed).await;
    }
    shared.stop.store(true, Ordering::Release);
    drop(exec_tx);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture.join();
        let _ = executor.join();
    })
    .await;
    shared.frames.close();
    let _ = encoder.await;

    Ok(Stats {
        frames_captured: shared.captured.load(Ordering::Relaxed),
        frames_sent: shared.sent.load(Ordering::Relaxed),
        frames_dropped: shared.frames.dropped(),
        actions,
    })
}

#[derive(Clone, Copy)]
struct ToolCtx<'a> {
    cfg: &'a EngineConfig,
    monitor: &'a MonitorInfo,
    shared: &'a Shared,
    exec: &'a std::sync::mpsc::Sender<Job>,
    events: &'a mpsc::Sender<EngineEvent>,
}

/// The same action repeated without changing the screen. Models tend to retry
/// a dead click forever instead of trying something else.
#[derive(Default)]
struct Repeat {
    label: Option<String>,
    no_ops: u32,
    /// `done` was already pushed back once since the screen last changed.
    doubted_done: bool,
}

/// Identical no-op actions allowed in a row before the engine refuses.
const MAX_NO_OP_REPEATS: u32 = 2;

/// Returns (ok, message for the model, whether input was performed).
async fn handle_tool(
    ctx: ToolCtx<'_>,
    name: &str,
    args: &serde_json::Value,
    paused_until: &mut Option<Instant>,
    command_at: &mut Option<Instant>,
    repeat: &mut Repeat,
    rec: &mut Option<Trace>,
) -> (bool, String, bool) {
    let cmd = match Command::from_tool_call(name, args) {
        Ok(c) => c,
        Err(e) => return (false, e.to_string(), false),
    };

    if let Action::Done(summary) = &cmd.action {
        // Models often claim success right after a click that missed. One push
        // back makes them look again; a second done is taken at its word.
        if repeat.no_ops > 0 && !repeat.doubted_done {
            repeat.doubted_done = true;
            return (
                false,
                "Not finished: your last action changed nothing on the screen, so it \
                 probably did not work. Look at the screen and try another way. If the \
                 task really is complete, call done again."
                    .into(),
                false,
            );
        }
        save_trace(ctx.cfg, ctx.events, rec).await;
        let _ = ctx
            .events
            .send(EngineEvent::TaskDone(summary.clone()))
            .await;
        return (true, "ok".into(), false);
    }

    if paused_until.is_some_and(|t| Instant::now() < t) {
        return (
            false,
            "The user is in control. Wait for new instructions.".into(),
            false,
        );
    }

    let label = cmd.action.to_string();
    let guarded = !matches!(cmd.action, Action::Wait(_));
    if guarded
        && repeat.label.as_deref() == Some(label.as_str())
        && repeat.no_ops >= MAX_NO_OP_REPEATS
    {
        return (
            false,
            "Not done: you already did exactly this and nothing on the screen changed. \
             Do not repeat it, try something else."
                .into(),
            false,
        );
    }

    if ctx.cfg.policy.needs_confirmation(&cmd) {
        let (tx, rx) = oneshot::channel();
        let asked = ctx
            .events
            .send(EngineEvent::Confirm {
                action: label.clone(),
                reply: tx,
            })
            .await;
        let approved = asked.is_ok()
            && matches!(
                tokio::time::timeout(ctx.cfg.confirm_timeout, rx).await,
                Ok(Ok(true))
            );
        if !approved {
            let _ = ctx.events.send(EngineEvent::Declined(label)).await;
            return (false, "The user declined this action.".into(), false);
        }
    }

    let recording = rec.is_some() && !matches!(cmd.action, Action::Wait(_));
    let before = if recording {
        latest_fingerprint(ctx.shared)
    } else {
        None
    };
    let (tx, rx) = oneshot::channel();
    let job = Job {
        ops: lower(&cmd.action, ctx.monitor),
        reply: tx,
    };
    if ctx.exec.send(job).is_err() {
        return (false, "input executor stopped".into(), false);
    }

    match rx.await {
        Ok(ExecResult::Done(took)) => {
            let now = Instant::now();
            ctx.shared.pacer.lock().on_action(now);
            ctx.shared.metrics.record(Stage::Execute, took);
            if let Some(start) = command_at.take() {
                ctx.shared.metrics.record(
                    Stage::CommandToAction,
                    now.saturating_duration_since(start + took),
                );
            }
            let _ = ctx
                .events
                .send(EngineEvent::Acted {
                    action: label.clone(),
                    took,
                })
                .await;
            // Live models answer a tool result right away. Without a frame of
            // the new screen ahead of it, the model acts blind on the old one.
            let fresh = fresh_frame_after(ctx.shared, now, ctx.cfg.result_wait).await;
            if let (Some(before), Some(trace)) = (before, rec.as_mut()) {
                let changed = latest_fingerprint(ctx.shared)
                    .map(|after| before.changed(&after))
                    .unwrap_or_default();
                trace.steps.push(Step {
                    tool: name.to_string(),
                    args: args.clone(),
                    before,
                    changed,
                });
            }
            if fresh {
                ctx.shared
                    .metrics
                    .record(Stage::ActionToFrame, now.elapsed());
                let started = now.checked_sub(took).unwrap_or(now);
                let changed = ctx.shared.last_change.lock().is_some_and(|c| c >= started);
                if changed {
                    *repeat = Repeat::default();
                    return (true, "done".into(), true);
                }
                if repeat.label.as_deref() == Some(label.as_str()) {
                    repeat.no_ops += 1;
                } else {
                    *repeat = Repeat {
                        label: Some(label),
                        no_ops: 1,
                        doubted_done: repeat.doubted_done,
                    };
                }
                (
                    true,
                    "done, but nothing on the screen changed.".into(),
                    true,
                )
            } else {
                (
                    true,
                    "done, but no new screenshot yet. Check the screen before the next step."
                        .into(),
                    true,
                )
            }
        }
        Ok(ExecResult::UserMoved) => {
            *paused_until = Some(Instant::now() + ctx.cfg.override_pause);
            let _ = ctx.events.send(EngineEvent::UserTookOver).await;
            (
                false,
                "The user moved the mouse and took control. Stop and wait for new instructions."
                    .into(),
                false,
            )
        }
        Ok(ExecResult::Failed(e)) => (false, e, false),
        Err(_) => (false, "input executor stopped".into(), false),
    }
}

fn latest_fingerprint(shared: &Shared) -> Option<Fingerprint> {
    let frame = shared.latest.lock().clone()?;
    Some(Fingerprint::of(&frame))
}

async fn save_trace(
    cfg: &EngineConfig,
    events: &mpsc::Sender<EngineEvent>,
    rec: &mut Option<Trace>,
) {
    let (Some(store), Some(trace)) = (cfg.traces.clone(), rec.take()) else {
        return;
    };
    if trace.steps.is_empty() {
        return;
    }
    let steps = trace.steps.len();
    match tokio::task::spawn_blocking(move || store.save(&trace)).await {
        Ok(Ok(path)) => {
            let _ = events.send(EngineEvent::Learned { steps, path }).await;
        }
        Ok(Err(e)) => {
            let _ = events
                .send(EngineEvent::Error(format!("saving the trace: {e}")))
                .await;
        }
        Err(_) => {}
    }
}

/// How long the screen must hold still before a replayed step looks at it.
const REPLAY_QUIET: Duration = Duration::from_millis(250);
/// Longest a replayed step waits for the screen to settle and match. Later
/// steps usually wait on a page their previous step loaded. The first only
/// checks the starting screen, and when that differs the model should start soon.
const REPLAY_WAIT: Duration = Duration::from_secs(4);
const REPLAY_FIRST_WAIT: Duration = Duration::from_millis(1500);

async fn wait_quiet(shared: &Shared, deadline: Instant) {
    while Instant::now() < deadline {
        let last = *shared.last_big_change.lock();
        if last.is_none_or(|t| t.elapsed() >= REPLAY_QUIET) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Runs the steps of a saved trace through the same path as model actions,
/// so confirmation, takeover and the kill switch all apply. Returns the steps
/// done and, if it stopped early, why.
async fn replay(
    ctx: ToolCtx<'_>,
    trace: &Trace,
    paused_until: &mut Option<Instant>,
    command_at: &mut Option<Instant>,
    rec: &mut Option<Trace>,
    actions: &mut u64,
) -> (Vec<String>, Option<String>) {
    let mut done = Vec::new();
    for step in trace.steps.iter().filter(|s| s.tool != "wait") {
        let first = done.is_empty();
        let deadline = Instant::now()
            + if first {
                REPLAY_FIRST_WAIT
            } else {
                REPLAY_WAIT
            };
        let mut why = Some("no screen yet".to_string());
        loop {
            wait_quiet(ctx.shared, deadline).await;
            if let Some(now) = latest_fingerprint(ctx.shared) {
                if !step.before.same_shape(&now) {
                    return (
                        done,
                        Some("the screen size is different from the recording".into()),
                    );
                }
                why = step.precondition(&now, first).err();
                if why.is_none() {
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if let Some(reason) = why {
            return (done, Some(reason));
        }
        let (ok, message, acted) = handle_tool(
            ctx,
            &step.tool,
            &step.args,
            paused_until,
            command_at,
            &mut Repeat::default(),
            rec,
        )
        .await;
        *actions += acted as u64;
        if !ok {
            return (done, Some(message));
        }
        done.push(
            Command::from_tool_call(&step.tool, &step.args)
                .map(|c| c.action.to_string())
                .unwrap_or_else(|_| step.tool.clone()),
        );
        let changed = rec
            .as_ref()
            .and_then(|t| t.steps.last())
            .map(|s| s.changed.clone())
            .unwrap_or_default();
        if let Err(reason) = step.postcondition(&changed) {
            return (done, Some(reason));
        }
    }
    (done, None)
}

async fn kill_wait(kill: Option<&KillSignal>) {
    match kill {
        Some(k) => k.wait().await,
        None => std::future::pending().await,
    }
}

/// Waits until a frame captured after `t` has been handed to the model.
async fn fresh_frame_after(shared: &Shared, t: Instant, limit: Duration) -> bool {
    let mut sent = shared.sent_captured.subscribe();
    let fresh = tokio::time::timeout(limit, sent.wait_for(|c| c.is_some_and(|c| c > t))).await;
    matches!(fresh, Ok(Ok(_)))
}

fn capture_loop<S: ScreenSource>(
    cfg: EngineConfig,
    mut source: S,
    shared: Arc<Shared>,
    events: mpsc::Sender<EngineEvent>,
) {
    let interval = Duration::from_secs_f64(1.0 / cfg.capture_hz.max(1) as f64);
    let monitor = source.monitor();
    let self_paced = source.self_paced();
    let mut differ = TileDiffer::new(cfg.tile);
    let mut masks: Arc<Vec<Rect>> = Arc::new(Vec::new());
    let mut masks_at: Option<Instant> = None;
    let mut seq = 0u64;
    let mut next = Instant::now();
    let mut failures = 0u32;

    while !shared.stop.load(Ordering::Acquire) {
        let t0 = Instant::now();
        let shot = match source.grab() {
            Ok(s) => {
                failures = 0;
                s
            }
            Err(e) => {
                failures += 1;
                if failures == 1 || failures.is_multiple_of(50) {
                    let _ = events.try_send(EngineEvent::Error(format!("capture failed: {e}")));
                }
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let captured_at = Instant::now();
        shared.metrics.record(Stage::Capture, captured_at - t0);
        shared.captured.fetch_add(1, Ordering::Relaxed);

        if masks_at.is_none_or(|t| captured_at - t > Duration::from_millis(500)) {
            let rects = source.private_rects();
            masks = Arc::new(to_frame_rects(&rects, &monitor, shot.width, shot.height));
            masks_at = Some(captured_at);
        }

        seq += 1;
        let frame = Frame {
            seq,
            width: shot.width,
            height: shot.height,
            pixels: shot.pixels,
            monitor,
            masks: masks.clone(),
            captured_at,
        };

        let t1 = Instant::now();
        let change = differ.diff(&frame);
        shared.metrics.record(Stage::Diff, t1.elapsed());
        if change.fraction() > cfg.pacer.min_change {
            *shared.last_change.lock() = Some(captured_at);
        }
        if change.fraction() > cfg.replay_settle_change {
            *shared.last_big_change.lock() = Some(captured_at);
        }
        *shared.latest.lock() = Some(frame.clone());

        if shared
            .pacer
            .lock()
            .on_frame(Instant::now(), change.fraction())
            == Decision::Send
        {
            shared.frames.put(frame);
        }

        if self_paced {
            continue;
        }
        next += interval;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    shared.frames.close();
}

/// Global logical rects to pixel rects inside this frame.
fn to_frame_rects(rects: &[Rect], m: &MonitorInfo, w: u32, h: u32) -> Vec<Rect> {
    let sx = w as f64 / m.width.max(1) as f64;
    let sy = h as f64 / m.height.max(1) as f64;
    let bounds = Rect::new(0, 0, w, h);
    rects
        .iter()
        .filter_map(|r| {
            Rect::new(r.x - m.x, r.y - m.y, r.w, r.h)
                .scale(sx, sy)
                .clip(&bounds)
        })
        .collect()
}

async fn encode_loop(
    cfg: EncodeConfig,
    shared: Arc<Shared>,
    up: mpsc::Sender<Uplink>,
    events: mpsc::Sender<EngineEvent>,
) {
    let mut encoder = Some(FrameEncoder::new(cfg));
    while let Some(frame) = shared.frames.take().await {
        let mut enc = encoder.take().expect("encoder is returned every iteration");
        let Ok((enc, result)) = tokio::task::spawn_blocking(move || {
            let r = enc.encode(&frame);
            (enc, r)
        })
        .await
        else {
            break;
        };
        encoder = Some(enc);

        match result {
            Ok(out) => {
                shared.metrics.record(Stage::Encode, out.took);
                shared
                    .metrics
                    .record(Stage::FrameAge, out.captured_at.elapsed());
                *shared.last_frame_sent.lock() = Some(Instant::now());
                let captured_at = out.captured_at;
                if up.send(Uplink::Frame(Arc::new(out))).await.is_err() {
                    break;
                }
                shared.sent_captured.send_replace(Some(captured_at));
                shared.sent.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                let _ = events.send(EngineEvent::Error(e.to_string())).await;
            }
        }
    }
}

fn executor_loop<I: InputSink>(
    mut sink: I,
    jobs: std::sync::mpsc::Receiver<Job>,
    override_px: i32,
    kill: Option<Arc<KillSignal>>,
) {
    let killed = || kill.as_ref().is_some_and(|k| k.fired());
    // Where we last left the cursor. If it is somewhere else now, a person moved it.
    let mut last_set: Option<(i32, i32)> = None;

    for job in jobs {
        if killed() {
            let _ = job
                .reply
                .send(ExecResult::Failed("stopped by the user".into()));
            continue;
        }
        if let (Some((ex, ey)), Some((cx, cy))) = (last_set, sink.cursor()) {
            if (ex - cx).abs() > override_px || (ey - cy).abs() > override_px {
                last_set = None;
                let _ = job.reply.send(ExecResult::UserMoved);
                continue;
            }
        }

        let start = Instant::now();
        let mut failed = None;
        // Buttons this job pressed and has not released yet.
        let mut held: Vec<MouseButton> = Vec::new();
        for op in &job.ops {
            if killed() {
                failed = Some("stopped by the user".to_string());
                break;
            }
            match op {
                InputOp::SleepMs(ms) => {
                    // In slices, so the kill switch does not wait out a long pause.
                    let until = Instant::now() + Duration::from_millis(*ms);
                    while !killed() {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        thread::sleep(left.min(Duration::from_millis(10)));
                    }
                    continue;
                }
                InputOp::Keys(combo) if combo.key == Some(Key::Named(NamedKey::Escape)) => {
                    if let Some(k) = &kill {
                        k.note_synthetic_escape(Instant::now());
                    }
                }
                _ => {}
            }
            if let Err(e) = sink.apply(op) {
                failed = Some(e);
                break;
            }
            match op {
                InputOp::MoveTo(x, y) => last_set = Some((*x, *y)),
                InputOp::Down(b) => held.push(*b),
                InputOp::Up(b) => held.retain(|h| h != b),
                _ => {}
            }
        }
        // Never leave a button pressed, whatever stopped the job.
        for b in held.drain(..) {
            let _ = sink.apply(&InputOp::Up(b));
        }
        let _ = job.reply.send(match failed {
            Some(e) => ExecResult::Failed(e),
            None => ExecResult::Done(start.elapsed()),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::RecordingSink;
    use crate::mock::{self, MockConfig};
    use crate::synth::SyntheticScreen;
    use serde_json::json;

    fn fast_cfg() -> EngineConfig {
        EngineConfig {
            capture_hz: 120,
            pacer: PacerConfig {
                min_interval: Duration::from_millis(20),
                action_interval: Duration::from_millis(20),
                settle: Duration::from_millis(10),
                max_wait: Duration::from_millis(200),
                min_change: 0.0005,
                heartbeat: None,
            },
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mock_script_runs_end_to_end() {
        let screen = SyntheticScreen::new(320, 200, 1.0);
        let pokes = screen.pokes.clone();
        let ops = Arc::new(Mutex::new(Vec::new()));
        let sink = RecordingSink {
            shared: Some(ops.clone()),
            ..Default::default()
        };

        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, down_rx) = mpsc::channel(16);
        mock::spawn(
            MockConfig {
                think: Duration::from_millis(1),
                script: vec![
                    ("click".into(), json!({"x": 500, "y": 500})),
                    ("type_text".into(), json!({"text": "hi"})),
                    ("done".into(), json!({"summary": "ok"})),
                ],
            },
            up_rx,
            down_tx,
        );

        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let metrics = Arc::new(Metrics::new());
        let engine = tokio::spawn(run(
            fast_cfg(),
            move || Ok(screen),
            move || Ok(sink),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            metrics.clone(),
        ));

        user_tx.send(UserInput::Text("go".into())).await.unwrap();
        let mut acted = 0;
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                ev = ev_rx.recv() => match ev {
                    Some(EngineEvent::Acted { .. }) => {
                        acted += 1;
                        pokes.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(EngineEvent::TaskDone(s)) => { assert_eq!(s, "ok"); break; }
                    Some(EngineEvent::Error(e)) => panic!("{e}"),
                    Some(_) => {}
                    None => panic!("engine ended early"),
                },
                _ = &mut deadline => panic!("timed out after {acted} actions"),
            }
        }
        user_tx.send(UserInput::Stop).await.unwrap();
        let stats = engine.await.unwrap().unwrap();

        assert_eq!(acted, 2);
        assert_eq!(stats.actions, 2);
        let ops = ops.lock();
        assert_eq!(ops[0], InputOp::MoveTo(160, 100));
        assert!(ops.contains(&InputOp::Text("hi".into())));
        assert!(metrics.count(Stage::CommandToAction) == 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn moving_the_mouse_takes_over() {
        struct Grabby(RecordingSink, u32);
        impl InputSink for Grabby {
            fn cursor(&mut self) -> Option<(i32, i32)> {
                // Only asked once we have moved the cursor ourselves, so any
                // answer far from our last move means the user grabbed it.
                self.1 += 1;
                Some((900, 900))
            }
            fn apply(&mut self, op: &InputOp) -> Result<(), String> {
                self.0.apply(op)
            }
        }

        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, down_rx) = mpsc::channel(16);
        mock::spawn(
            MockConfig {
                think: Duration::from_millis(1),
                script: vec![
                    ("click".into(), json!({"x": 10, "y": 10})),
                    ("click".into(), json!({"x": 20, "y": 20})),
                ],
            },
            up_rx,
            down_tx,
        );
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let engine = tokio::spawn(run(
            fast_cfg(),
            || Ok(SyntheticScreen::new(100, 100, 1.0)),
            || Ok(Grabby(RecordingSink::default(), 0)),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        user_tx.send(UserInput::Text("go".into())).await.unwrap();

        let got = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = ev_rx.recv().await {
                if matches!(ev, EngineEvent::UserTookOver) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(got);
        user_tx.send(UserInput::Stop).await.unwrap();
        assert_eq!(engine.await.unwrap().unwrap().actions, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sensitive_action_waits_for_approval() {
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, down_rx) = mpsc::channel(16);
        mock::spawn(
            MockConfig {
                think: Duration::from_millis(1),
                script: vec![(
                    "press_keys".into(),
                    json!({"keys": "enter", "sensitive": true}),
                )],
            },
            up_rx,
            down_tx,
        );
        let ops = Arc::new(Mutex::new(Vec::new()));
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let engine = tokio::spawn(run(
            fast_cfg(),
            || Ok(SyntheticScreen::new(100, 100, 1.0)),
            {
                let ops = ops.clone();
                move || {
                    Ok(RecordingSink {
                        shared: Some(ops),
                        ..Default::default()
                    })
                }
            },
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        user_tx.send(UserInput::Text("go".into())).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    EngineEvent::Confirm { reply, .. } => {
                        assert!(ops.lock().is_empty(), "must not act before approval");
                        reply.send(false).unwrap();
                    }
                    EngineEvent::Declined(_) => return,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        user_tx.send(UserInput::Stop).await.unwrap();
        engine.await.unwrap().unwrap();
        assert!(ops.lock().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_result_follows_a_fresh_frame() {
        let screen = SyntheticScreen::new(64, 64, 1.0);
        let pokes = screen.pokes.clone();
        let (up_tx, mut up_rx) = mpsc::channel(64);
        let (down_tx, down_rx) = mpsc::channel(16);
        // A model that clicks once and records what it is sent afterwards.
        let model = tokio::spawn(async move {
            down_tx.send(Downlink::Ready).await.unwrap();
            let mut prompted = false;
            let mut after_call = Vec::new();
            let mut called = false;
            while let Some(m) = up_rx.recv().await {
                match m {
                    Uplink::Text(_) => prompted = true,
                    Uplink::Frame(_) if prompted && !called => {
                        called = true;
                        down_tx
                            .send(Downlink::ToolCall {
                                id: "1".into(),
                                name: "click".into(),
                                args: json!({"x": 1, "y": 1}),
                            })
                            .await
                            .unwrap();
                    }
                    Uplink::Frame(_) if called => after_call.push("frame"),
                    Uplink::ToolResult { .. } => {
                        after_call.push("result");
                        return after_call;
                    }
                    _ => {}
                }
            }
            after_call
        });

        let mut cfg = fast_cfg();
        // Slow enough that an unchanged screen cannot slip a frame in by accident.
        cfg.pacer.min_interval = Duration::from_millis(100);
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let engine = tokio::spawn(run(
            cfg,
            move || Ok(screen),
            || Ok(RecordingSink::default()),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                if matches!(ev, EngineEvent::Acted { .. }) {
                    pokes.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        user_tx.send(UserInput::Text("go".into())).await.unwrap();

        let seen = tokio::time::timeout(Duration::from_secs(5), model)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(seen.first(), Some(&"frame"), "got {seen:?}");
        assert_eq!(seen.last(), Some(&"result"));
        user_tx.send(UserInput::Stop).await.unwrap();
        engine.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_follows_a_fresh_frame() {
        let (up_tx, mut up_rx) = mpsc::channel(64);
        let (down_tx, down_rx) = mpsc::channel(16);
        let mut cfg = fast_cfg();
        cfg.pacer.min_interval = Duration::from_millis(300);
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx) = mpsc::channel(64);
        down_tx.send(Downlink::Ready).await.unwrap();
        let engine = tokio::spawn(run(
            cfg,
            || Ok(SyntheticScreen::new(64, 64, 1.0)),
            || Ok(RecordingSink::default()),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        // Let the session's opening frame go out, so the request has to wait
        // for a new one instead of riding on that.
        assert!(matches!(up_rx.recv().await, Some(Uplink::Frame(_))));
        user_tx.send(UserInput::Text("go".into())).await.unwrap();
        let next = tokio::time::timeout(Duration::from_secs(5), up_rx.recv())
            .await
            .unwrap();
        assert!(matches!(next, Some(Uplink::Frame(_))), "got {next:?}");
        let next = up_rx.recv().await;
        assert!(matches!(next, Some(Uplink::Text(_))), "got {next:?}");
        user_tx.send(UserInput::Stop).await.unwrap();
        drop(down_tx);
        engine.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn done_right_after_a_missed_click_is_pushed_back_once() {
        let (up_tx, mut up_rx) = mpsc::channel(64);
        let (down_tx, down_rx) = mpsc::channel(16);
        let model = tokio::spawn(async move {
            down_tx.send(Downlink::Ready).await.unwrap();
            let mut calls = vec![
                ("click", json!({"x": 100, "y": 100})),
                ("done", json!({"summary": "clicked it"})),
                ("done", json!({"summary": "clicked it"})),
            ]
            .into_iter();
            let mut results = Vec::new();
            while let Some(m) = up_rx.recv().await {
                match m {
                    Uplink::Text(_) => {}
                    Uplink::ToolResult { ok, message, .. } => results.push((ok, message)),
                    _ => continue,
                }
                let Some((name, args)) = calls.next() else {
                    break;
                };
                down_tx
                    .send(Downlink::ToolCall {
                        id: "c".into(),
                        name: name.into(),
                        args,
                    })
                    .await
                    .unwrap();
            }
            results
        });
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let mut cfg = fast_cfg();
        cfg.pacer.min_change = 0.3;
        let engine = tokio::spawn(run(
            cfg,
            || Ok(SyntheticScreen::new(64, 64, 1.0)),
            || Ok(RecordingSink::default()),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        user_tx.send(UserInput::Text("go".into())).await.unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(10), ev_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(ev, EngineEvent::TaskDone(_)) {
                break;
            }
        }
        user_tx.send(UserInput::Stop).await.unwrap();
        engine.await.unwrap().unwrap();
        let results = model.await.unwrap();
        assert!(results[0].1.contains("nothing on the screen changed"));
        assert!(!results[1].0 && results[1].1.contains("Not finished"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeating_a_no_op_action_is_refused() {
        let (up_tx, mut up_rx) = mpsc::channel(64);
        let (down_tx, down_rx) = mpsc::channel(16);
        // Clicks the same spot four times on a screen that never changes.
        let model = tokio::spawn(async move {
            down_tx.send(Downlink::Ready).await.unwrap();
            let mut results = Vec::new();
            let mut prompted = false;
            while let Some(m) = up_rx.recv().await {
                let call = match m {
                    Uplink::Text(_) => {
                        prompted = true;
                        true
                    }
                    Uplink::ToolResult { ok, message, .. } => {
                        results.push((ok, message));
                        results.len() < 4
                    }
                    _ => false,
                };
                if prompted && call {
                    down_tx
                        .send(Downlink::ToolCall {
                            id: "c".into(),
                            name: "click".into(),
                            args: json!({"x": 100, "y": 100}),
                        })
                        .await
                        .unwrap();
                }
                if results.len() == 4 {
                    return results;
                }
            }
            results
        });
        let ops = Arc::new(Mutex::new(Vec::new()));
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, _ev_rx) = mpsc::channel(64);
        let mut cfg = fast_cfg();
        // The synthetic caret is one of four tiles here. On a real screen it is
        // far below the noise floor, so keep it there.
        cfg.pacer.min_change = 0.3;
        let engine = tokio::spawn(run(
            cfg,
            || Ok(SyntheticScreen::new(64, 64, 1.0)),
            {
                let ops = ops.clone();
                move || {
                    Ok(RecordingSink {
                        shared: Some(ops),
                        ..Default::default()
                    })
                }
            },
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        user_tx.send(UserInput::Text("go".into())).await.unwrap();
        let results = tokio::time::timeout(Duration::from_secs(10), model)
            .await
            .unwrap()
            .unwrap();
        user_tx.send(UserInput::Stop).await.unwrap();
        engine.await.unwrap().unwrap();

        assert!(results[0].0 && results[0].1.contains("nothing on the screen changed"));
        assert!(results[1].0);
        assert!(!results[2].0 && results[2].1.contains("try something else"));
        assert!(!results[3].0);
        let clicks = ops
            .lock()
            .iter()
            .filter(|o| matches!(o, InputOp::Click(..)))
            .count();
        assert_eq!(clicks, 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kill_switch_ends_the_run_mid_action() {
        let (up_tx, up_rx) = mpsc::channel(16);
        let (down_tx, down_rx) = mpsc::channel(16);
        mock::spawn(
            MockConfig {
                think: Duration::from_millis(1),
                script: vec![
                    ("wait".into(), json!({"ms": 5000})),
                    ("click".into(), json!({"x": 1, "y": 1})),
                ],
            },
            up_rx,
            down_tx,
        );
        let kill = Arc::new(KillSignal::default());
        let mut cfg = fast_cfg();
        cfg.kill = Some(kill.clone());
        let ops = Arc::new(Mutex::new(Vec::new()));
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let engine = tokio::spawn(run(
            cfg,
            || Ok(SyntheticScreen::new(64, 64, 1.0)),
            {
                let ops = ops.clone();
                move || {
                    Ok(RecordingSink {
                        shared: Some(ops),
                        ..Default::default()
                    })
                }
            },
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        user_tx.send(UserInput::Text("go".into())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let fired_at = Instant::now();
        kill.fire();
        tokio::time::timeout(Duration::from_secs(1), engine)
            .await
            .expect("engine must stop within a second")
            .unwrap()
            .unwrap();
        assert!(fired_at.elapsed() < Duration::from_millis(500));
        let mut killed = false;
        while let Ok(ev) = ev_rx.try_recv() {
            killed |= matches!(ev, EngineEvent::Killed);
        }
        assert!(killed);
        assert!(!ops.lock().iter().any(|o| matches!(o, InputOp::Click(..))));
    }

    #[test]
    fn executor_aborts_and_releases_a_held_button() {
        let kill = Arc::new(KillSignal::default());
        let ops = Arc::new(Mutex::new(Vec::new()));
        let sink = RecordingSink {
            shared: Some(ops.clone()),
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let k = kill.clone();
        let exec = thread::spawn(move || executor_loop(sink, rx, 4, Some(k)));
        let (reply, done) = oneshot::channel();
        tx.send(Job {
            ops: vec![
                InputOp::MoveTo(0, 0),
                InputOp::Down(MouseButton::Left),
                InputOp::SleepMs(2000),
                InputOp::MoveTo(50, 50),
                InputOp::Up(MouseButton::Left),
            ],
            reply,
        })
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        kill.fire();
        let r = done.blocking_recv().unwrap();
        assert!(matches!(r, ExecResult::Failed(_)));
        drop(tx);
        exec.join().unwrap();
        let ops = ops.lock();
        assert!(!ops.contains(&InputOp::MoveTo(50, 50)));
        assert_eq!(ops.last(), Some(&InputOp::Up(MouseButton::Left)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn speech_is_forwarded_with_a_fresh_frame() {
        let (up_tx, mut up_rx) = mpsc::channel(64);
        let (down_tx, down_rx) = mpsc::channel(16);
        let mut cfg = fast_cfg();
        cfg.pacer.min_interval = Duration::from_millis(300);
        let (user_tx, user_rx) = mpsc::channel(16);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        down_tx.send(Downlink::Ready).await.unwrap();
        let engine = tokio::spawn(run(
            cfg,
            || Ok(SyntheticScreen::new(64, 64, 1.0)),
            || Ok(RecordingSink::default()),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        assert!(matches!(up_rx.recv().await, Some(Uplink::Frame(_))));
        user_tx.send(UserInput::Audio(vec![1; 320])).await.unwrap();
        user_tx.send(UserInput::AudioEnd).await.unwrap();
        let mut got = Vec::new();
        while got.len() < 3 {
            match tokio::time::timeout(Duration::from_secs(2), up_rx.recv()).await {
                Ok(Some(Uplink::Audio(_))) => got.push("audio"),
                Ok(Some(Uplink::AudioEnd)) => got.push("end"),
                Ok(Some(Uplink::Frame(_))) => got.push("frame"),
                other => panic!("unexpected {other:?} after {got:?}"),
            }
        }
        // Speaking forces a new look at the screen.
        assert!(got.contains(&"frame"), "{got:?}");
        assert!(got.contains(&"audio") && got.contains(&"end"));

        down_tx
            .send(Downlink::Audio {
                pcm: vec![5; 10],
                rate: 24_000,
            })
            .await
            .unwrap();
        down_tx.send(Downlink::Interrupted).await.unwrap();
        let mut speech = false;
        let mut interrupted = false;
        while let Ok(Some(ev)) =
            tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await
        {
            speech |= matches!(ev, EngineEvent::Speech { rate: 24_000, .. });
            interrupted |= matches!(ev, EngineEvent::Interrupted);
        }
        assert!(speech && interrupted);
        user_tx.send(UserInput::Stop).await.unwrap();
        engine.await.unwrap().unwrap();
    }

    /// Changes the synthetic screen on every click, the way a real UI reacts.
    struct PokeSink {
        pokes: Arc<AtomicU64>,
        ops: Arc<Mutex<Vec<InputOp>>>,
    }

    impl InputSink for PokeSink {
        fn cursor(&mut self) -> Option<(i32, i32)> {
            None
        }
        fn apply(&mut self, op: &InputOp) -> Result<(), String> {
            if matches!(op, InputOp::Click(..)) {
                self.pokes.fetch_add(1, Ordering::Relaxed);
            }
            self.ops.lock().push(op.clone());
            Ok(())
        }
    }

    /// One session: sends `request`, returns the events up to the task's end
    /// and the input it performed.
    async fn replay_session(
        store: &TraceStore,
        width: u32,
        script: Vec<(String, serde_json::Value)>,
        request: &str,
    ) -> (Vec<EngineEvent>, Vec<InputOp>) {
        let mut screen = SyntheticScreen::new(width, 200, 1.0);
        // The blinking caret is not part of the task.
        screen.private = vec![Rect::new(40, 40, 2, 18)];
        let ops = Arc::new(Mutex::new(Vec::new()));
        let sink = PokeSink {
            pokes: screen.pokes.clone(),
            ops: ops.clone(),
        };
        let (up_tx, up_rx) = mpsc::channel(64);
        let (down_tx, down_rx) = mpsc::channel(64);
        mock::spawn(
            MockConfig {
                think: Duration::from_millis(1),
                script,
            },
            up_rx,
            down_tx,
        );
        let mut cfg = fast_cfg();
        cfg.traces = Some(store.clone());
        cfg.replay_settle_change = 0.05;
        let (user_tx, user_rx) = mpsc::channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(64);
        let engine = tokio::spawn(run(
            cfg,
            move || Ok(screen),
            move || Ok(sink),
            ModelLink {
                up: up_tx,
                down: down_rx,
            },
            user_rx,
            ev_tx,
            Arc::new(Metrics::new()),
        ));
        user_tx.send(UserInput::Text(request.into())).await.unwrap();
        let mut events = Vec::new();
        let mut done = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(15), ev_rx.recv()).await {
            if let EngineEvent::Error(e) = &ev {
                panic!("{e}");
            }
            let learned = matches!(ev, EngineEvent::Learned { .. });
            done |= matches!(ev, EngineEvent::TaskDone(_));
            events.push(ev);
            // A trace is saved right before TaskDone, so stop once both are in.
            if done
                && (learned
                    || events
                        .iter()
                        .any(|e| matches!(e, EngineEvent::Learned { .. })))
            {
                break;
            }
        }
        assert!(done, "no TaskDone in {events:?}");
        user_tx.send(UserInput::Stop).await.unwrap();
        engine.await.unwrap().unwrap();
        let ops = ops.lock().clone();
        (events, ops)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finished_requests_replay_without_the_model() {
        let dir = std::env::temp_dir().join(format!("freedive-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TraceStore::new(&dir);
        let clicks = vec![
            ("click".to_string(), json!({"x": 500, "y": 500})),
            ("click".to_string(), json!({"x": 200, "y": 800})),
        ];
        let mut script = clicks.clone();
        script.push(("done".into(), json!({"summary": "model did it"})));

        // First time the model does the work and the run is saved.
        let (events, learned_ops) = replay_session(&store, 320, script, "Open the thing").await;
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::Learned { steps: 2, .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::TaskDone(s) if s == "model did it")));

        // Second time the model is never asked: its script would click elsewhere.
        let elsewhere = vec![
            ("click".to_string(), json!({"x": 900, "y": 100})),
            ("done".to_string(), json!({"summary": "model did it"})),
        ];
        let (events, ops) = replay_session(&store, 320, elsewhere.clone(), "open the thing.").await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                EngineEvent::Replayed {
                    steps: 2,
                    finished: true,
                    ..
                }
            )),
            "{events:?}"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::TaskDone(s) if s.contains("replaying 2"))));
        assert_eq!(ops, learned_ops);

        // A screen that does not match hands the request to the model at once.
        let (events, ops) = replay_session(&store, 400, elsewhere, "Open the thing").await;
        assert!(
            events.iter().any(|e| matches!(
                e,
                EngineEvent::Replayed {
                    steps: 0,
                    finished: false,
                    ..
                }
            )),
            "{events:?}"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, EngineEvent::TaskDone(s) if s == "model did it")));
        assert_eq!(ops[0], InputOp::MoveTo(360, 20));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn private_rects_map_to_frame_pixels() {
        let m = MonitorInfo {
            x: 100,
            y: 50,
            width: 1000,
            height: 500,
            scale: 2.0,
        };
        let r = to_frame_rects(&[Rect::new(150, 100, 100, 100)], &m, 2000, 1000);
        assert_eq!(r, vec![Rect::new(100, 100, 200, 200)]);
        assert!(to_frame_rects(&[Rect::new(5000, 0, 10, 10)], &m, 2000, 1000).is_empty());
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use crate::input::RecordingSink;
    use crate::synth::SyntheticScreen;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backend_failure_is_reported() {
        let (up, _up_rx) = mpsc::channel(1);
        let (_down_tx, down) = mpsc::channel(1);
        let (_user_tx, user) = mpsc::channel(1);
        let (ev, _ev_rx) = mpsc::channel(8);
        let r = run(
            EngineConfig::default(),
            || Ok(SyntheticScreen::new(10, 10, 1.0)),
            || Err::<RecordingSink, _>("no accessibility permission".to_string()),
            ModelLink { up, down },
            user,
            ev,
            Arc::new(Metrics::new()),
        )
        .await;
        assert_eq!(r.unwrap_err(), "input control: no accessibility permission");
    }
}
