#![cfg_attr(not(feature = "native"), allow(dead_code))]

mod background;
mod evals;
mod gemini;
#[cfg(feature = "native")]
mod native;
mod providers;
mod tray;
#[cfg(feature = "native")]
mod voice;

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use freedive_core::encode::EncodeConfig;
use freedive_core::engine::{self, EngineConfig, EngineEvent, ModelLink, Stats, UserInput};
use freedive_core::input::RecordingSink;
use freedive_core::metrics::Metrics;
use freedive_core::mock::{self, MockConfig};
use freedive_core::pacer::PacerConfig;
use freedive_core::synth::SyntheticScreen;
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};

#[derive(Parser)]
#[command(
    name = "freedive",
    version,
    about = "Real-time computer use for any model"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start a session. Type requests in the terminal.
    Run(RunArgs),
    /// Measure engine overhead with a synthetic screen and a scripted model.
    Bench(BenchArgs),
    /// Measure capture, diff and encode speed on this machine.
    CaptureTest(CaptureArgs),
    /// Check permissions and setup.
    Doctor,
    /// Menu bar app: type or speak requests, allow actions, stop.
    #[cfg(feature = "tray")]
    Tray(TrayCliArgs),
}

#[cfg(feature = "tray")]
#[derive(Args)]
struct TrayCliArgs {
    /// Model for requests, as for run.
    #[arg(long, env = "FREEDIVE_MODEL", default_value = "gemini-live")]
    model: String,
    /// Start with replay of finished requests turned on.
    #[arg(long)]
    replay: bool,
}

#[derive(Args, Clone)]
struct Tuning {
    /// Longest edge of frames sent to the model, in pixels.
    #[arg(long, default_value_t = 1280)]
    max_edge: u32,
    /// JPEG quality, 1 to 100.
    #[arg(long, default_value_t = 70)]
    quality: u8,
    /// Minimum milliseconds between frames sent to the model.
    #[arg(long, default_value_t = 1000)]
    min_interval_ms: u64,
    /// Minimum milliseconds before the first frame after an action.
    #[arg(long, default_value_t = 250)]
    action_interval_ms: u64,
    /// Milliseconds the screen must be still before a frame counts as settled.
    #[arg(long, default_value_t = 120)]
    settle_ms: u64,
}

impl Tuning {
    fn engine(&self) -> EngineConfig {
        EngineConfig {
            pacer: PacerConfig {
                min_interval: Duration::from_millis(self.min_interval_ms),
                action_interval: Duration::from_millis(self.action_interval_ms),
                settle: Duration::from_millis(self.settle_ms),
                ..Default::default()
            },
            encode: EncodeConfig {
                max_edge: self.max_edge,
                quality: self.quality.clamp(1, 100),
            },
            ..Default::default()
        }
    }
}

#[derive(Args)]
struct RunArgs {
    /// Model as provider:model, for example gemini-live:gemini-3.1-flash-live-preview,
    /// gemini:gemini-3-flash-preview, openai:<model>, anthropic:<model>, ollama:<model>,
    /// openrouter:<vendor/model>, or mock.
    #[arg(long, env = "FREEDIVE_MODEL", default_value = "gemini-live")]
    model: String,
    /// Override the provider's API address (local servers, proxies, openai-compatible).
    #[arg(long)]
    base_url: Option<String>,
    /// Ask a live model for TEXT replies instead of AUDIO (only some models allow it).
    #[arg(long)]
    text_replies: bool,
    /// Black out windows of this app before anything is sent. Repeatable.
    #[arg(long = "mask", value_name = "APP")]
    masks: Vec<String>,
    /// Monitor index from `freedive doctor`. Defaults to the primary monitor.
    #[arg(long)]
    monitor: Option<usize>,
    /// Capture at full physical resolution instead of logical size.
    #[arg(long)]
    native_res: bool,
    /// Send this request once the session is ready instead of waiting for the terminal.
    /// The session ends when the model calls `done`.
    #[arg(long)]
    task: Option<String>,
    /// End the session after this many seconds.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<u64>,
    /// Talk to the model through the microphone and hear its replies (live models).
    #[arg(long)]
    voice: bool,
    /// Play a 16 bit WAV file into the session as speech once it is ready, to
    /// test voice without a microphone. The session ends when the model calls done.
    #[arg(long, value_name = "WAV")]
    voice_file: Option<std::path::PathBuf>,
    /// Do not play the model's speech.
    #[arg(long)]
    mute: bool,
    /// With voice on a model that cannot hear (all but gemini-live), how speech
    /// becomes text: auto, gemini or openai. Auto uses OpenAI for OpenAI models
    /// when OPENAI_API_KEY is set, otherwise Gemini.
    #[arg(long, default_value = "auto")]
    stt: String,
    /// Run without the double Escape kill switch (only where it is not supported).
    #[arg(long)]
    no_kill_switch: bool,
    /// Write every frame sent to the model into this folder, for debugging.
    #[arg(long, value_name = "DIR")]
    save_frames: Option<std::path::PathBuf>,
    /// Background mode: see and control only this app (by name), without
    /// moving your mouse, so you can keep working. macOS only for now.
    #[arg(long, value_name = "APP")]
    app: Option<String>,
    /// Save requests that finish and replay them next time without the model,
    /// as long as the screen matches. Traces hold typed text and small screen thumbnails.
    #[arg(long)]
    replay: bool,
    /// Folder for replay traces.
    #[arg(long, value_name = "DIR")]
    traces: Option<std::path::PathBuf>,
    /// Print engine events to stdout as JSON lines, for a controlling app
    /// such as the menu bar. Answers to confirmations are read from stdin as y or n.
    #[arg(long)]
    json_events: bool,
    /// Write how the session ended and its timings to this file as JSON.
    #[arg(long, value_name = "FILE")]
    report: Option<std::path::PathBuf>,
    #[command(flatten)]
    tuning: Tuning,
}

#[derive(Args)]
struct BenchArgs {
    /// Run the real tasks in this folder (see tasks/) instead of the synthetic
    /// engine benchmark. Each task drives the real desktop.
    #[arg(long, value_name = "DIR")]
    tasks: Option<std::path::PathBuf>,
    /// Model for --tasks, as for run.
    #[arg(long, env = "FREEDIVE_MODEL", default_value = "gemini-live")]
    model: String,
    /// Attempts per task.
    #[arg(long, default_value_t = 1)]
    runs: usize,
    /// Only tasks whose name contains this.
    #[arg(long)]
    only: Option<String>,
    /// Append one JSON line per attempt to this file.
    #[arg(long, value_name = "FILE")]
    out: Option<std::path::PathBuf>,
    /// Run tasks with --replay, so attempts after a pass replay it. Compare
    /// with a run without it to see what replay saves.
    #[arg(long)]
    replay: bool,
    #[arg(long, default_value_t = 2560)]
    width: u32,
    #[arg(long, default_value_t = 1440)]
    height: u32,
    /// Number of scripted actions.
    #[arg(long, default_value_t = 40)]
    actions: usize,
    /// Simulated model latency in milliseconds.
    #[arg(long, default_value_t = 0)]
    think_ms: u64,
    #[command(flatten)]
    tuning: Tuning,
}

#[derive(Args)]
struct CaptureArgs {
    #[arg(long, default_value_t = 5)]
    seconds: u64,
    #[arg(long)]
    monitor: Option<usize>,
    #[arg(long)]
    native_res: bool,
    #[arg(long, default_value_t = 1280)]
    max_edge: u32,
}

#[tokio::main]
async fn main() {
    // tokio-tungstenite is built without a default TLS crypto backend, so pick one.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Run(a) => run(a).await,
        Cmd::Bench(a) => bench(a).await,
        Cmd::CaptureTest(a) => capture_test(a),
        Cmd::Doctor => doctor(),
        #[cfg(feature = "tray")]
        Cmd::Tray(a) => tray::run(tray::TrayArgs {
            model: a.model,
            replay: a.replay,
        }),
    };
    // A pending terminal read cannot be cancelled and would keep the runtime
    // from shutting down, so leave without waiting for it.
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn model_link(
    capacity: usize,
) -> (
    ModelLink,
    mpsc::Receiver<freedive_core::protocol::Uplink>,
    mpsc::Sender<freedive_core::protocol::Downlink>,
) {
    let (up_tx, up_rx) = mpsc::channel(capacity);
    let (down_tx, down_rx) = mpsc::channel(capacity);
    (
        ModelLink {
            up: up_tx,
            down: down_rx,
        },
        up_rx,
        down_tx,
    )
}

#[cfg(feature = "native")]
async fn run(a: RunArgs) -> Result<()> {
    use native::{NativeInput, NativeScreen, ScreenOptions};

    if a.app.is_some() && !cfg!(target_os = "macos") {
        bail!("background mode (--app) is macOS only for now");
    }
    let voice_on = a.voice || a.voice_file.is_some();

    let (link, up_rx, down_tx) = model_link(256);
    let up_rx = match &a.save_frames {
        Some(dir) => save_frames(dir.clone(), up_rx)?,
        None => up_rx,
    };
    connect_model(&a, up_rx, down_tx).await?;

    let mut engine_cfg = a.tuning.engine();
    if a.app.is_some() {
        // Window capture is a one shot grab, not a stream, so poll it gently.
        engine_cfg.capture_hz = engine_cfg.capture_hz.min(10);
    }
    if a.replay {
        let dir = a.traces.clone().unwrap_or_else(default_traces_dir);
        eprintln!("replay on, traces in {}", dir.display());
        engine_cfg.traces = Some(freedive_core::replay::TraceStore::new(dir));
    }
    if !a.no_kill_switch {
        let kill = Arc::new(freedive_core::kill::KillSignal::default());
        native::watch_kill_switch(kill.clone())
            .map_err(|e| anyhow::anyhow!("{e}. Pass --no-kill-switch to run without it."))?;
        engine_cfg.kill = Some(kill);
    }

    let screen_opts = ScreenOptions {
        monitor: a.monitor,
        logical: !a.native_res,
        fps: 60,
        mask_apps: a.masks.clone(),
    };
    let metrics = Arc::new(Metrics::new());
    // Room for a few seconds of 20 ms mic chunks if the engine falls behind.
    let (user_tx, user_rx) = mpsc::channel(256);
    let (ev_tx, ev_rx) = mpsc::channel(256);

    let pending: Pending = Arc::new(Mutex::new(Confirms::default()));
    let scripted = a.task.is_some() || a.voice_file.is_some();

    let outcome = Arc::new(parking_lot::Mutex::new(Outcome::default()));
    let started = std::time::Instant::now();
    let audio_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let speaker = Arc::new(voice::Speaker::default());
    let speech: Option<SpeechOut> = if voice_on && !a.mute {
        let player = voice::Player::start(speaker.clone(), audio_stop.clone())?;
        Some(Arc::new(move |s: Option<(&[i16], u32)>| match s {
            Some((pcm, rate)) => player.play(pcm, rate),
            None => player.clear(),
        }))
    } else {
        None
    };
    if a.voice {
        voice::start_mic(user_tx.clone(), speaker.clone(), audio_stop.clone())?;
    }
    let on_ready: Option<Box<dyn FnOnce() + Send>> = a.voice_file.clone().map(|path| {
        let tx = user_tx.clone();
        Box::new(move || {
            if let Err(e) = voice::start_wav(&path, tx, Duration::from_millis(500)) {
                eprintln!("[error] voice file: {e:#}");
            }
        }) as Box<dyn FnOnce() + Send>
    });
    tokio::spawn(print_events(
        ev_rx,
        pending.clone(),
        user_tx.clone(),
        a.task.clone(),
        Session {
            stop_on_done: scripted,
            json: a.json_events,
            on_ready,
            speech,
            outcome: outcome.clone(),
        },
    ));
    // With --task or --voice, stdin may be closed or not a terminal, so its end must not stop the session.
    tokio::spawn(read_terminal(
        user_tx.clone(),
        pending,
        metrics.clone(),
        !scripted && !a.voice,
    ));
    if let Some(secs) = a.timeout {
        let user_tx = user_tx.clone();
        let outcome = outcome.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            eprintln!("[timeout] {secs}s passed, stopping");
            outcome.lock().timed_out = true;
            let _ = user_tx.send(UserInput::Stop).await;
        });
    }
    {
        let user_tx = user_tx.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = user_tx.send(UserInput::Stop).await;
            }
        });
    }

    if !a.masks.is_empty() {
        eprintln!("masking: {}", a.masks.join(", "));
    }
    if a.voice {
        eprintln!("speak a request, or type one and press enter. /quit to stop.");
    } else if !scripted {
        eprintln!("type a request and press enter. /stats for timings, /quit to stop.");
    }
    if !a.no_kill_switch {
        eprintln!("press Escape twice anywhere to stop the agent.\n");
    }

    let stats = match a.app.clone() {
        #[cfg(all(target_os = "macos", feature = "native"))]
        Some(app) => {
            let app2 = app.clone();
            engine::run(
                engine_cfg,
                move || background::WindowScreen::open(&app),
                move || background::BackgroundInput::open(&app2),
                link,
                user_rx,
                ev_tx,
                metrics.clone(),
            )
            .await
        }
        _ => {
            engine::run(
                engine_cfg,
                move || NativeScreen::open(screen_opts),
                NativeInput::open,
                link,
                user_rx,
                ev_tx,
                metrics.clone(),
            )
            .await
        }
    }
    .map_err(anyhow::Error::msg)?;

    audio_stop.store(true, std::sync::atomic::Ordering::Release);
    print_summary(&stats, &metrics);
    if let Some(path) = &a.report {
        let r = report_json(&outcome.lock(), started.elapsed(), &stats, &metrics);
        std::fs::write(path, r.to_string())?;
    }
    Ok(())
}

/// Sits between the engine and the adapter and writes each frame to disk.
fn save_frames(
    dir: std::path::PathBuf,
    mut rx: mpsc::Receiver<freedive_core::protocol::Uplink>,
) -> Result<mpsc::Receiver<freedive_core::protocol::Uplink>> {
    use freedive_core::protocol::Uplink;
    std::fs::create_dir_all(&dir)?;
    let (tx, out) = mpsc::channel(64);
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Uplink::Frame(f) = &msg {
                let path = dir.join(format!("frame-{:05}.jpg", f.seq));
                let jpeg = f.clone();
                tokio::task::spawn_blocking(move || std::fs::write(path, &jpeg.jpeg));
            }
            if tx.send(msg).await.is_err() {
                break;
            }
        }
    });
    Ok(out)
}

/// Starts the adapter for `--model` on the given link.
/// Picks how speech becomes text for a model that cannot hear.
fn transcriber(choice: &str, kind: providers::Kind) -> Result<freedive_core::step::Transcribe> {
    use providers::stt;
    let has = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty());
    let openai_model = matches!(
        kind,
        providers::Kind::OpenAi | providers::Kind::OpenAiRealtime
    );
    let pick = match choice {
        "auto" if openai_model && has("OPENAI_API_KEY") => "openai",
        "auto" if has("GEMINI_API_KEY") => "gemini",
        "auto" if has("OPENAI_API_KEY") => "openai",
        "auto" => {
            bail!("voice on this model needs GEMINI_API_KEY or OPENAI_API_KEY for speech to text")
        }
        other => other,
    };
    let key = |k: &str| std::env::var(k).map_err(|_| anyhow::anyhow!("--stt {pick} needs {k}"));
    Ok(match pick {
        "gemini" => {
            eprintln!("speech to text: gemini-3.1-flash-lite");
            stt::gemini(
                "https://generativelanguage.googleapis.com/v1beta",
                "gemini-3.1-flash-lite",
                key("GEMINI_API_KEY")?,
            )
        }
        "openai" => {
            eprintln!("speech to text: gpt-4o-mini-transcribe");
            stt::openai(
                "https://api.openai.com/v1",
                "gpt-4o-mini-transcribe",
                key("OPENAI_API_KEY")?,
            )
        }
        other => bail!("unknown --stt {other}, use auto, gemini or openai"),
    })
}

async fn connect_model(
    a: &RunArgs,
    up_rx: mpsc::Receiver<freedive_core::protocol::Uplink>,
    down_tx: mpsc::Sender<freedive_core::protocol::Downlink>,
) -> Result<()> {
    use freedive_core::{step, tools};
    use providers::Kind;

    let spec = providers::parse_spec(&a.model, a.base_url.as_deref())?;
    let key = spec.api_key()?;
    let mut prompt = tools::system_prompt(tools::Os::current());
    if let Some(app) = &a.app {
        prompt.push_str(&background::prompt_note(app));
    }
    let key_or_fail = || {
        key.clone()
            .ok_or_else(|| anyhow::anyhow!("missing API key"))
    };
    let voice = a.voice || a.voice_file.is_some();
    let ears = match spec.kind {
        Kind::GeminiLive | Kind::Mock => None,
        _ if voice => Some(transcriber(&a.stt, spec.kind)?),
        _ => None,
    };
    match spec.kind {
        Kind::GeminiLive => {
            let cfg = gemini::GeminiConfig {
                api_key: key_or_fail()?,
                model: spec.model.clone(),
                system_prompt: prompt,
                modality: if a.text_replies { "TEXT" } else { "AUDIO" }.to_string(),
            };
            eprintln!("connecting to {} ...", spec.model);
            gemini::connect(cfg, up_rx, down_tx).await?;
        }
        Kind::Gemini => {
            let m = providers::gemini_step::GeminiStep::new(
                &spec.base_url,
                &spec.model,
                key_or_fail()?,
                prompt,
            );
            eprintln!("using {} in step mode", spec.model);
            step::spawn_with_ears(m, ears, up_rx, down_tx);
        }
        Kind::OpenAi => {
            let m = providers::openai::OpenAiChat::new(&spec.base_url, &spec.model, key, prompt);
            eprintln!("using {} at {} in step mode", spec.model, spec.base_url);
            step::spawn_with_ears(m, ears, up_rx, down_tx);
        }
        Kind::Anthropic => {
            let m = providers::anthropic::AnthropicMessages::new(
                &spec.base_url,
                &spec.model,
                key_or_fail()?,
                prompt,
            );
            eprintln!("using {} in step mode", spec.model);
            step::spawn_with_ears(m, ears, up_rx, down_tx);
        }
        Kind::OpenAiRealtime => {
            eprintln!("connecting to {} ...", spec.model);
            let m = providers::openai_realtime::Realtime::connect(
                &spec.base_url,
                &spec.model,
                &key_or_fail()?,
                &prompt,
            )
            .await?;
            step::spawn_with_ears(m, ears, up_rx, down_tx);
        }
        Kind::Mock => {
            mock::spawn(
                MockConfig {
                    think: Duration::from_millis(300),
                    script: vec![
                        ("move_mouse".into(), json!({"x": 500, "y": 500})),
                        (
                            "done".into(),
                            json!({"summary": "moved the mouse to the middle"}),
                        ),
                    ],
                },
                up_rx,
                down_tx,
            );
        }
    }
    Ok(())
}

#[cfg(not(feature = "native"))]
async fn run(_: RunArgs) -> Result<()> {
    bail!("built without the `native` feature, so there is no screen or input backend")
}

/// Plays model speech, or with None drops what has not played yet.
type SpeechOut = Arc<dyn Fn(Option<(&[i16], u32)>) + Send + Sync>;

struct Session {
    /// Scripted runs end when the model calls `done`.
    stop_on_done: bool,
    json: bool,
    on_ready: Option<Box<dyn FnOnce() + Send>>,
    speech: Option<SpeechOut>,
    outcome: Arc<parking_lot::Mutex<Outcome>>,
}

fn default_traces_dir() -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".freedive").join("traces")
}

/// The machine readable form of an event, None for audio.
fn event_json(ev: &EngineEvent) -> Option<serde_json::Value> {
    Some(match ev {
        EngineEvent::Ready => json!({ "type": "ready" }),
        EngineEvent::Transcript(t) => json!({ "type": "transcript", "text": t }),
        EngineEvent::Heard(t) => json!({ "type": "heard", "text": t }),
        EngineEvent::Acted { action, took } => {
            json!({ "type": "acted", "action": action, "ms": took.as_secs_f64() * 1000.0 })
        }
        EngineEvent::Declined(a) => json!({ "type": "declined", "action": a }),
        EngineEvent::Confirm { action, .. } => json!({ "type": "confirm", "action": action }),
        EngineEvent::UserTookOver => json!({ "type": "took_over" }),
        EngineEvent::TaskDone(s) => json!({ "type": "done", "summary": s }),
        EngineEvent::Error(e) => json!({ "type": "error", "message": e }),
        EngineEvent::Killed => json!({ "type": "killed" }),
        EngineEvent::Replayed {
            steps,
            finished,
            reason,
            ..
        } => json!({ "type": "replayed", "steps": steps, "finished": finished, "reason": reason }),
        EngineEvent::Learned { steps, .. } => json!({ "type": "learned", "steps": steps }),
        EngineEvent::Speech { .. } | EngineEvent::Interrupted => return None,
    })
}

#[derive(Debug, Default)]
struct Outcome {
    /// Steps replayed from a saved run, and whether replay finished the task.
    replayed: usize,
    replay_finished: bool,
    /// Trace saved by this run.
    learned: Option<std::path::PathBuf>,
    /// The model's summary when it called `done`.
    done: Option<String>,
    killed: bool,
    timed_out: bool,
    errors: Vec<String>,
}

fn report_json(
    o: &Outcome,
    elapsed: Duration,
    stats: &Stats,
    metrics: &Metrics,
) -> serde_json::Value {
    use freedive_core::metrics::Stage;
    let stages: serde_json::Map<String, serde_json::Value> = Stage::ALL
        .iter()
        .filter(|s| metrics.count(**s) > 0)
        .map(|s| {
            let ms = |p| metrics.percentile(*s, p) as f64 / 1000.0;
            (
                s.name().to_string(),
                json!({ "n": metrics.count(*s), "p50_ms": ms(50.0), "p90_ms": ms(90.0), "max_ms": ms(100.0) }),
            )
        })
        .collect();
    json!({
        "done": o.done,
        "killed": o.killed,
        "timed_out": o.timed_out,
        "errors": o.errors,
        "replayed": o.replayed,
        "replay_finished": o.replay_finished,
        "learned": o.learned,
        "elapsed_ms": elapsed.as_millis() as u64,
        "actions": stats.actions,
        "frames_sent": stats.frames_sent,
        "stages": stages,
    })
}

/// With a scripted `task`, sends it once the model is ready and stops the
/// session when the model calls `done`.
async fn print_events(
    mut rx: mpsc::Receiver<EngineEvent>,
    pending: Pending,
    user: mpsc::Sender<UserInput>,
    mut task: Option<String>,
    mut session: Session,
) {
    let scripted = session.stop_on_done;
    while let Some(ev) = rx.recv().await {
        if session.json {
            if let Some(v) = event_json(&ev) {
                println!("{v}");
            }
        }
        match ev {
            EngineEvent::Ready => {
                eprintln!("[ready]");
                if let Some(t) = task.take() {
                    eprintln!("> {t}");
                    let _ = user.send(UserInput::Text(t)).await;
                }
                if let Some(f) = session.on_ready.take() {
                    f();
                }
            }
            EngineEvent::Speech { pcm, rate } => {
                if let Some(s) = &session.speech {
                    s(Some((&pcm, rate)));
                }
            }
            EngineEvent::Interrupted => {
                if let Some(s) = &session.speech {
                    s(None);
                }
            }
            EngineEvent::Heard(t) => eprintln!("you: {t}"),
            EngineEvent::Transcript(t) if session.json => eprintln!("model: {t}"),
            EngineEvent::Transcript(t) => println!("model: {t}"),
            EngineEvent::Acted { action, took } => {
                eprintln!("  -> {action} ({:.1} ms)", took.as_secs_f64() * 1000.0)
            }
            EngineEvent::Declined(a) => eprintln!("  x  declined: {a}"),
            EngineEvent::Confirm { action, reply } => {
                let mut p = pending.lock().await;
                if p.closed {
                    eprintln!("  ?  model wants to: {action}. No one can answer, so no.");
                    let _ = reply.send(false);
                } else {
                    eprintln!("  ?  model wants to: {action}. allow? [y/N]");
                    p.reply = Some(reply);
                }
            }
            EngineEvent::UserTookOver => {
                eprintln!("  || you moved the mouse, agent paused. type to continue.")
            }
            EngineEvent::TaskDone(s) => {
                eprintln!("[done] {s}");
                session.outcome.lock().done = Some(s);
                if scripted {
                    let _ = user.send(UserInput::Stop).await;
                }
            }
            EngineEvent::Error(e) => {
                eprintln!("[error] {e}");
                session.outcome.lock().errors.push(e);
            }
            EngineEvent::Replayed {
                steps,
                took,
                finished,
                reason,
            } => {
                match (finished, reason) {
                    (true, _) => eprintln!("[replay] {steps} steps in {:.1}s", took.as_secs_f64()),
                    (false, Some(r)) => eprintln!(
                        "[replay] stopped after {steps} steps ({r}), handing over to the model"
                    ),
                    (false, None) => {}
                }
                let mut o = session.outcome.lock();
                o.replayed = steps;
                o.replay_finished = finished;
            }
            EngineEvent::Learned { steps, path } => {
                eprintln!("[learned] {steps} steps saved for replay");
                session.outcome.lock().learned = Some(path);
            }
            EngineEvent::Killed => {
                eprintln!("[stopped] double Escape");
                session.outcome.lock().killed = true;
            }
        }
    }
}

/// The confirmation waiting for a y or n from the terminal.
#[derive(Default)]
struct Confirms {
    reply: Option<oneshot::Sender<bool>>,
    /// Stdin has ended, so no answer can come.
    closed: bool,
}

type Pending = Arc<Mutex<Confirms>>;

async fn read_terminal(
    tx: mpsc::Sender<UserInput>,
    pending: Pending,
    metrics: Arc<Metrics>,
    stop_at_eof: bool,
) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // Escape pressed in this terminal arrives here as control characters.
        let line: String = line.chars().filter(|c| !c.is_control()).collect();
        let line = line.trim().to_string();
        if let Some(reply) = pending.lock().await.reply.take() {
            let yes = matches!(line.to_lowercase().as_str(), "y" | "yes");
            let _ = reply.send(yes);
            continue;
        }
        match line.as_str() {
            "" => {}
            "/quit" | "/exit" => {
                let _ = tx.send(UserInput::Stop).await;
                return;
            }
            "/stats" => eprintln!("{}", metrics.report()),
            _ => {
                if tx.send(UserInput::Text(line)).await.is_err() {
                    return;
                }
            }
        }
    }
    // Nobody is left to approve anything, so say no now instead of letting
    // the model wait out the confirmation timeout.
    let mut p = pending.lock().await;
    p.closed = true;
    if let Some(reply) = p.reply.take() {
        let _ = reply.send(false);
    }
    drop(p);
    if stop_at_eof {
        let _ = tx.send(UserInput::Stop).await;
    }
}

fn print_summary(stats: &Stats, metrics: &Metrics) {
    eprintln!(
        "\nframes captured {}, sent {}, dropped {}, actions {}\n",
        stats.frames_captured, stats.frames_sent, stats.frames_dropped, stats.actions
    );
    eprintln!("{}", metrics.report());
}

async fn bench(a: BenchArgs) -> Result<()> {
    if let Some(dir) = a.tasks.clone() {
        // Spawns a run per task and waits on it, so keep it off the runtime.
        return tokio::task::spawn_blocking(move || {
            evals::run_all(evals::EvalArgs {
                tasks: &dir,
                model: &a.model,
                runs: a.runs.max(1),
                out: a.out.as_deref(),
                only: a.only.as_deref(),
                replay: a.replay,
            })
        })
        .await?;
    }
    let mut cfg = a.tuning.engine();
    cfg.capture_hz = 60;
    let screen = SyntheticScreen::new(a.width, a.height, 1.0);
    let pokes = screen.pokes.clone();

    let mut script: Vec<_> = (0..a.actions)
        .map(|i| {
            let x = (i * 137) % 1000;
            ("click".to_string(), json!({ "x": x, "y": 500 }))
        })
        .collect();
    script.push(("done".into(), json!({ "summary": "bench finished" })));

    let (link, up_rx, down_tx) = model_link(64);
    mock::spawn(
        MockConfig {
            think: Duration::from_millis(a.think_ms),
            script,
        },
        up_rx,
        down_tx,
    );

    let metrics = Arc::new(Metrics::new());
    let (user_tx, user_rx) = mpsc::channel(4);
    let (ev_tx, mut ev_rx) = mpsc::channel(256);

    eprintln!(
        "bench: {}x{} synthetic screen, {} actions, {} ms think",
        a.width, a.height, a.actions, a.think_ms
    );
    let started = std::time::Instant::now();
    let engine = tokio::spawn(engine::run(
        cfg,
        move || Ok(screen),
        || Ok(RecordingSink::default()),
        link,
        user_rx,
        ev_tx,
        metrics.clone(),
    ));
    user_tx.send(UserInput::Text("go".into())).await?;

    while let Some(ev) = ev_rx.recv().await {
        match ev {
            // The fake UI reacts to every action, like a real one would.
            EngineEvent::Acted { .. } => {
                pokes.fetch_add(1, Ordering::Relaxed);
            }
            EngineEvent::TaskDone(_) => break,
            EngineEvent::Error(e) => bail!(e),
            _ => {}
        }
    }
    let elapsed = started.elapsed();
    user_tx.send(UserInput::Stop).await?;
    let stats = engine.await?.map_err(anyhow::Error::msg)?;
    print_summary(&stats, &metrics);
    eprintln!(
        "wall time {:.2}s, {:.1} actions/s",
        elapsed.as_secs_f64(),
        stats.actions as f64 / elapsed.as_secs_f64()
    );
    Ok(())
}

#[cfg(feature = "native")]
fn capture_test(a: CaptureArgs) -> Result<()> {
    use freedive_core::diff::TileDiffer;
    use freedive_core::encode::FrameEncoder;
    use freedive_core::engine::ScreenSource;
    use freedive_core::frame::Frame;
    use freedive_core::metrics::Stage;
    use std::time::Instant;

    let mut screen = native::NativeScreen::open(native::ScreenOptions {
        monitor: a.monitor,
        logical: !a.native_res,
        fps: 60,
        mask_apps: vec![],
    })
    .map_err(anyhow::Error::msg)?;
    let m = screen.monitor();
    eprintln!(
        "monitor {}x{} at {},{} scale {}. move some windows around for {}s ...",
        m.width, m.height, m.x, m.y, m.scale, a.seconds
    );

    let metrics = Metrics::new();
    let mut differ = TileDiffer::new(32);
    let mut enc = FrameEncoder::new(EncodeConfig {
        max_edge: a.max_edge,
        quality: 70,
    });
    let end = Instant::now() + Duration::from_secs(a.seconds);
    let (mut fresh, mut size) = (0u32, (0, 0));
    let mut last_ptr = std::ptr::null();

    while Instant::now() < end {
        let t = Instant::now();
        let c = screen.grab().map_err(anyhow::Error::msg)?;
        if Arc::as_ptr(&c.pixels) == last_ptr {
            continue;
        }
        last_ptr = Arc::as_ptr(&c.pixels);
        metrics.record(Stage::Capture, t.elapsed());
        fresh += 1;
        size = (c.width, c.height);
        let f = Frame {
            seq: fresh as u64,
            width: c.width,
            height: c.height,
            pixels: c.pixels,
            monitor: m,
            masks: Arc::new(vec![]),
            captured_at: Instant::now(),
        };
        let t = Instant::now();
        differ.diff(&f);
        metrics.record(Stage::Diff, t.elapsed());
        let out = enc.encode(&f).map_err(anyhow::Error::msg)?;
        metrics.record(Stage::Encode, out.took);
    }

    eprintln!(
        "{fresh} new frames at {}x{} ({:.1} fps while things were moving)\n",
        size.0,
        size.1,
        fresh as f64 / a.seconds as f64
    );
    eprintln!("{}", metrics.report());
    Ok(())
}

#[cfg(not(feature = "native"))]
fn capture_test(_: CaptureArgs) -> Result<()> {
    bail!("built without the `native` feature")
}

#[cfg(feature = "native")]
fn doctor() -> Result<()> {
    use freedive_core::engine::ScreenSource;

    let ok = |s: &str| eprintln!("  ok    {s}");
    let bad = |s: &str| eprintln!("  FAIL  {s}");

    eprintln!("monitors:");
    match native::monitor_list() {
        Ok(list) => {
            for (i, (name, m, primary)) in list.iter().enumerate() {
                eprintln!(
                    "  [{i}] {name} {}x{} at {},{} scale {}{}",
                    m.width,
                    m.height,
                    m.x,
                    m.y,
                    m.scale,
                    if *primary { " (primary)" } else { "" }
                );
            }
        }
        Err(e) => bad(&format!("listing monitors: {e}")),
    }

    eprintln!("checks:");
    match native::NativeScreen::open(native::ScreenOptions {
        monitor: None,
        logical: true,
        fps: 30,
        mask_apps: vec![],
    })
    .and_then(|mut s| s.grab())
    {
        Ok(c) => ok(&format!("screen capture works ({}x{})", c.width, c.height)),
        Err(e) => bad(&format!(
            "screen capture: {e}. On macOS: System Settings > Privacy & Security > Screen Recording"
        )),
    }
    match native::NativeInput::open() {
        Ok(mut i) => match freedive_core::input::InputSink::cursor(&mut i) {
            Some((x, y)) => ok(&format!("input control works (cursor at {x},{y})")),
            None => bad("input control: cannot read cursor"),
        },
        Err(e) => bad(&format!(
            "input control: {e}. On macOS: System Settings > Privacy & Security > Accessibility"
        )),
    }
    if std::env::var("GEMINI_API_KEY").is_ok_and(|k| !k.is_empty()) {
        ok("GEMINI_API_KEY is set");
    } else {
        bad("GEMINI_API_KEY is not set");
    }
    Ok(())
}

#[cfg(not(feature = "native"))]
fn doctor() -> Result<()> {
    bail!("built without the `native` feature")
}
