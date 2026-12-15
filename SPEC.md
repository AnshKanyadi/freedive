# freedive spec

freedive is an open source engine for real-time computer use. It watches the screen, listens to the user, talks to a model over a streaming connection, and performs the model's actions with low latency. Any model that speaks a supported streaming protocol can drive it.

This document is the source of truth for what we are building and in what order.

## 1. Goals

1. **Fast.** Minimize the time from "user finishes asking" to "first action happens", and from "action happens" to "model sees the result".
2. **Model agnostic.** Gemini Live first, then OpenAI Realtime, then local models. Swapping models is a config change.
3. **Private by default.** Sensitive windows are blacked out before a frame ever leaves the machine. Nothing is written to disk unless the user asks for a trace.
4. **User stays in charge.** Physical input always wins. Risky actions wait for confirmation. There is always a kill switch.
5. **Measurable.** Every stage is timed. We publish benchmark numbers and the harness that produced them.

### Non-goals (for now)

- Training or hosting models.
- A polished consumer app. A CLI and an MCP server come first. A menu bar app can come later.
- Driving remote VMs. This runs on the machine it controls.

## 2. Key insight

Streaming model APIs do not accept real video today. Gemini Live takes individual JPEG or PNG frames, capped at about one per second. OpenAI Realtime takes images as conversation items. So "send a live video stream" is not the win.

The win is **choosing the right frame and sending it at the right moment**:

- Do not send frames on a fixed timer. Send when the screen has changed and then **settled** (stopped changing for a short window, default 120 ms).
- Right after the engine performs an action, the next settled frame is the most valuable frame in the session. It goes out at the earliest moment the rate limit allows, under a shorter floor (`action_interval`, default 250 ms) than the idle one.
- The tool result for an action is held until that frame has been sent (at most `result_wait`, default 3 s). Live models answer a tool result immediately, so without this they plan the next step on the old screen.
- If nothing changed, send nothing. Static screens cost zero tokens.
- If the screen keeps changing (video, animation), send at most every `max_wait` so the model is not starved.

Everything else in the design serves this: cheap change detection, a latest-only frame slot so the model never sees stale frames, and fast encoding.

## 3. Architecture

```
            capture thread                         tokio runtime
 ┌──────────────────────────────────┐   ┌───────────────────────────────────────┐
 │ grab frame (30 to 60 Hz)         │   │                                       │
 │ diff vs previous (tile compare)  │   │  encoder task                         │
 │ pacer decides: send or skip  ────┼──►│  (latest-only slot, drops stale)      │
 │ window list -> privacy rects     │   │  downscale + mask + JPEG              │
 └──────────────────────────────────┘   │        │                              │
                ▲                       │        ▼                              │
                │ action timestamps     │  model adapter (websocket)  ◄── text  │
                │                       │        │                     ◄── mic  │
 ┌──────────────┴───────────────────┐   │        ▼ tool calls                   │
 │ executor thread                  │◄──┤  safety gate (confirm, override)      │
 │ mouse, keyboard, scroll          │   │                                       │
 │ detects user taking over         ├──►│  tool results back to the model       │
 └──────────────────────────────────┘   └───────────────────────────────────────┘
```

### 3.1 Threads and tasks

| Unit | Kind | Why |
|---|---|---|
| Capture | OS thread | Platform capture APIs block. Keeps the async runtime free. |
| Encoder | tokio task + `spawn_blocking` | CPU bound, runs only when the pacer says send. |
| Model adapter | tokio task (reader and writer halves) | Network IO. |
| Executor | OS thread | Input APIs are blocking and some are not `Send`. |
| Stdin / mic | tokio task / OS thread | User input. |

Communication is by channels only. No shared mutable state except atomics for counters.

### 3.2 Backpressure rules

- **Frames:** latest-only slot. If the encoder or network is slow, older frames are dropped and counted. The model always gets the freshest frame.
- **Audio:** bounded queue of 20 ms chunks. If more than 500 ms is queued, drop the oldest chunks. Audio is never allowed to delay frames or actions.
- **Actions:** unbounded but in order. Actions are never dropped. A stop command clears the queue.

### 3.3 Frame pipeline

1. **Capture.** Raw RGBA in physical pixels. Monitor origin, logical size and scale factor are attached.
2. **Diff.** Split into 32x32 tiles. Compare each tile against the previous frame with an early exit memcmp per tile row. Output: dirty tile count, fraction, bounding box. Target under 1 ms for 1080p on one core.
3. **Pace.** See section 2. Inputs: change fraction, timestamps, last action time. Output: send or skip.
4. **Encode.** Downscale so the long edge is at most 1280 px (configurable), black out privacy rects, JPEG at quality 70. Target under 15 ms for 1440p input.
5. **Send.** Base64 into the adapter's wire format.

### 3.4 Coordinates

The model works in a normalized grid: x and y from 0 to 1000 over the image it was sent, origin top left. The engine maps that to logical screen points using the monitor of the frame:

```
screen_x = monitor.x + x / 1000 * monitor.width
screen_y = monitor.y + y / 1000 * monitor.height
```

This avoids every retina and downscale bug, and Gemini models are already good with 0 to 1000 grids.

### 3.5 Tools exposed to the model

| Tool | Args | Notes |
|---|---|---|
| `click` | `x`, `y`, `button` (left/right/middle), `double` | |
| `type_text` | `text` | |
| `press_keys` | `keys` like `cmd+shift+t` or `enter` | |
| `scroll` | `x`, `y`, `dy`, `dx` | wheel ticks, positive is down/right |
| `move_mouse` | `x`, `y` | hover menus |
| `drag` | `x1`, `y1`, `x2`, `y2` | |
| `wait` | `ms` (max 5000) | |
| `done` | `summary` | ends the task |

Every action tool also takes `sensitive: bool`. The system prompt tells the model to set it for sending messages, deleting, purchasing, or posting. One tool definition list renders to Gemini function declarations, JSON Schema for OpenAI, and MCP.

### 3.6 Safety

- **User override.** Before each action the executor reads the cursor. If it is more than 4 px from where the engine last put it, the user moved the mouse. The agent pauses for 3 s (configurable) and the model is told "user took control".
- **Confirmation.** `sensitive: true`, or a key combo on the local deny list (`cmd+q`, `cmd+delete`, `cmd+backspace`, `ctrl+alt+delete`, ...), waits for the user to approve in the terminal or the tray. When stdin has closed (scripts, the benchmark) nobody can answer, so the request is declined at once.
- **Kill switch.** Double Escape anywhere (milestone 2), and Ctrl+C in the terminal.
- **No-op loops.** When an action leaves the screen unchanged, the tool result says so. The same action after two such no-ops in a row is refused and the model is told to try something else. `wait` is exempt. A `done` right after a no-op is pushed back once with "your last action changed nothing", because models often claim success after a missed click. A second `done` is accepted.
- **Scroll size.** Scroll amounts are wheel ticks, capped at 15 per call. Models sometimes pass pixels (hundreds), which jumps a page to its end.
- **Privacy.** `--mask "1Password" --mask "Messages"` blacks out windows of those apps. Masking happens on the downscaled buffer right before JPEG, so unmasked pixels never exist in anything sent.

### 3.7 Model adapters

All adapters implement the same channel interface:

```
Uplink:   Frame(jpeg) | Audio(pcm16) | Text(str) | ToolResult{id, name, ok, message}
Downlink: Ready | ToolCall{id, name, args} | Transcript(str) | TurnDone | Error(str) | Closed
```

| Adapter | Milestone | Transport |
|---|---|---|
| `mock` | 1 | in process, scripted, for tests and engine benchmarks |
| `gemini` | 1 | Gemini Live websocket. The latest frame rides on the next message: in `functionResponse.parts` of a `toolResponse`, or as a `clientContent` turn with the user's request. Frames sent as `realtimeInput` are taken in concurrently, so the model answers before it has seen them. |
| `openai` | 3 | Realtime websocket, frames as `input_image` items |
| `local` | 3 | OpenAI compatible chat endpoint (llama.cpp, vLLM) in step mode |

## 4. Metrics

Each action gets a trace with these timestamps:

- `frame_captured`, `frame_sent`, `tool_call_received`, `action_done`, `next_frame_settled`, `next_frame_sent`

Histograms (p50, p90, p99) per stage: capture, diff, encode, model think, execute, settle. Plus the headline number:

- **command to first action:** user finishes the request (Enter, or end of speech) to the first input event.

`freedive bench` runs the full pipeline against synthetic frames and the mock model to measure engine overhead alone. `freedive bench --model gemini --task tasks/*.toml` runs scripted real tasks and prints the same table.

## 5. CLI

```
freedive run [--model PROVIDER:MODEL] [--mask APP]... [--monitor N] [--max-edge 1280] [--quality 70]
             [--task "request"] [--timeout SECONDS]   # scripted: send one request, end on done or timeout
             [--voice] [--mute] [--stt auto|gemini|openai]  # talk instead of typing
             [--voice-file speech.wav]                # play a WAV in as speech, for tests
freedive bench [--frames 600] [--width 2560 --height 1440]
freedive bench --tasks tasks/ --model PROVIDER:MODEL [--runs N] [--only NAME] [--out results.jsonl]
                                         # real tasks on this desktop, pass rate and latency
freedive capture-test [--seconds 5]      # capture, diff and encode timings on this machine
freedive doctor                          # permissions and environment check
```

Models are picked with one string, `provider:model`:

| Provider | Transport | Key |
|---|---|---|
| `gemini-live` | Gemini Live websocket, streaming (default) | `GEMINI_API_KEY` |
| `gemini` | Gemini `generateContent`, step mode | `GEMINI_API_KEY` |
| `openai-realtime` | OpenAI Realtime websocket, streaming | `OPENAI_API_KEY` |
| `openai` | Chat Completions, step mode. `--base-url` points it at Ollama, vLLM, LM Studio or OpenRouter. | `OPENAI_API_KEY` (optional for local) |
| `anthropic` | Messages API, step mode | `ANTHROPIC_API_KEY` |
| `mock` | in process, scripted | none |

Step mode means one request per step: the adapter keeps the conversation, sends the request or tool results with the latest frame attached, and turns the reply's tool calls into `Downlink::ToolCall`s. Streaming adapters keep a socket open. Both sit behind the same Uplink/Downlink interface, so the engine does not know which one it is driving.

Env: `FREEDIVE_MODEL` (default `gemini-live:gemini-3.1-flash-live-preview`).

## 6. Code layout

```
crates/core     pure logic, no platform deps, fully unit tested
  frame.rs      Frame, Rect, MonitorInfo
  diff.rs       tile differ
  pacer.rs      send/skip policy
  latest.rs     latest-only slot with drop counter
  encode.rs     downscale, mask, jpeg
  action.rs     Action, key combos, coordinate mapping, risk policy
  tools.rs      tool definitions and renderers
  protocol.rs   Uplink / Downlink
  mock.rs       mock model
  metrics.rs    stage histograms and report
  engine.rs     wires capture, pacer, encoder, model and executor together
crates/cli      binary: native capture (xcap), input (enigo), gemini adapter, CLI
```

## 7. Milestones

The aim is feature parity with the best open source voice agents, then a lead on two things they lack: one fast engine that runs on macOS, Windows and Linux, and published, reproducible latency numbers.

**M1: it works (done)**
Core pipeline, native capture and input, Gemini Live adapter, text prompts and scripted `--task` runs, confirmation prompts, user override, no-op loop guard, `bench`, `capture-test`, `doctor`.

**M2: kill switch**
Global double Escape stops the session from any app: clears the action queue, releases held keys and mouse buttons, ends the run. Runs refuse to start if the hotkey cannot be registered.

**M3: any model**
`provider:model` selection and the adapters in section 5: Gemini step mode, OpenAI Realtime, OpenAI compatible (covers local servers), Anthropic. Each adapter has unit tests on its wire format against recorded shapes.

**M4: voice**
Mic input (cpal, 16 kHz PCM16, 20 ms chunks) streamed to live adapters, model audio played back. An energy detector (`core/src/audio.rs`) sends only speech, with 200 ms of pre-roll, and marks its end after 1 s of quiet. Its threshold follows the room: the noise floor drops at once and rises slowly, and speech has to be three times louder than it, between fixed bounds, so a whisper in a quiet room counts and a fan in a noisy one does not. The mic is gated while the speaker plays, so the model does not hear itself without echo cancellation. When speech starts the engine forces a fresh frame, and the Gemini adapter sends that frame as video once, because a spoken request has no message to attach it to and lasts long enough for the image to be taken in first. `--voice-file` feeds a WAV through the same path in real time. Models that cannot hear (every adapter but Gemini Live) get voice through speech to text in the shared step driver: audio is buffered while the user speaks, sent to `gpt-4o-mini-transcribe` or `gemini-3.1-flash-lite` when they stop, shown as `you: ...`, and then handled exactly like a typed request. `--stt auto` uses OpenAI for OpenAI models when `OPENAI_API_KEY` is set and Gemini otherwise. Bursts under 300 ms are ignored.

**M5: measured**
`tasks/*.toml`: harmless tasks, each a request, a timeout, an optional start state (`[setup] app` and `url`, opened with `open -a`) and a `[check]` on the end state (`front_app`, `url_contains` for Safari and Chrome, `finder_window`). `freedive bench --tasks` runs every attempt as a fresh `freedive run --task --report` process, so each gets a clean session and the kill switch, then checks the desktop with AppleScript. A pass needs both the model calling `done` and the check holding. It prints pass rate, median time, actions, command to first action and think time per task, and appends one JSON line per attempt to `--out`. Double Escape during an attempt stops the whole benchmark. Published numbers go in the README with the commit, model and machine they came from. Checks are macOS only for now (M9).

**M6: replay**
A task that worked once runs again without the model (`run --replay`, opt in). A typed request that ends in `done` is saved to `~/.freedive/traces/<hash of the normalized request>.json`. Per step it stores the tool call, a fingerprint of the screen it acted on (mean colour of a 32 column grid, rows by aspect ratio, cells under privacy masks excluded) and the cells that changed after it. Waits are not stored.

On a request with a trace, each step first waits for the screen to settle (no more than 0.5% of tiles changing for 250 ms) and to match: for pointer steps the 5 by 5 cells around the target, and for every step but a leading shortcut no more than 15% of cells different overall. It then runs through the same path as a model action, so confirmation of sensitive steps, mouse takeover and the kill switch apply unchanged. After it at least 30% of the cells it changed when recorded must change again. The first step waits up to 1.5 s for a match, later ones 4 s, and a different screen size fails at once. On the first mismatch the request goes to the model with a note listing the steps already done. A fully replayed request ends with `done` without the model, and the trace is refreshed. Works in any app because the checks are on pixels, not a DOM.

Traces contain typed text and 32 column thumbnails of the screen, which is why replay is opt in. `freedive bench --replay` runs tasks with it and deletes the trace of any attempt that fails its check. Measured as first attempt versus replayed attempts.

**M7: menu bar**
`freedive tray` (tray-icon and tao, `tray` cargo feature, on by default). The menu shows the current status and has New request, Listen (voice), Allow, Deny, Stop, Replay finished requests and Quit. Each request runs as a child `freedive run --json-events --task ...` (or `--voice` for Listen), so the tray uses the same engine, permissions, kill switch and replay as the CLI, and a crash in a session cannot take the menu down. `--json-events` prints one JSON object per engine event on stdout. The tray answers confirmations by writing `y` or `n` to the child's stdin and stops it with `/quit`, ending it after 5 s if it does not exit. Text entry and the allow prompt use native dialogs (AppleScript, PowerShell, zenity) rather than a GUI toolkit. Session logs go to `~/.freedive/tray.log`. On Linux the build needs the GTK 3 and appindicator development packages; `--no-default-features --features native` builds without the tray.

**M8: background mode**
`run --app NAME` works inside one app while the user keeps the mouse and keyboard. macOS is done; Windows (UI Automation) and Linux (AT-SPI) refuse with a message until M9.

On macOS the session's screen is the app's frontmost visible window (where its key events land) (xcap window capture at up to 10 Hz), and its position at start is the coordinate space. Input goes to that process only, never the real cursor:
- A left click asks accessibility for the element at the point and walks up to four parents. A text field gets focus. Anything with `AXPress` is pressed. Otherwise the click is posted to the process with `CGEventPostToPid`. Other buttons, double clicks and drags are always posted.
- Typing and shortcuts are key events posted to the process from a private event source, so the user's own modifier keys do not leak in. Key codes follow the ANSI layout.
- Points follow the window if it moves during the session.
- There is no takeover detection, since the user is expected to keep working. The kill switch still applies.
- The model is told it only has this app, because global shortcuts such as cmd+space never reach it.
Needs Accessibility permission. Apps that ignore posted events (some games and Electron views) only work where accessibility can press.

**M9: Windows and Linux**
Done without hardware to test on:
- CI (`.github/workflows/ci.yml`) runs fmt, clippy with `-D warnings` and the tests on macOS, Windows and Ubuntu, plus a Linux build without the menu bar.
- `freedive-core` passes clippy for the Linux and Windows targets from macOS.
- `super`, `win` and `windows` in a shortcut are the Windows or Super key (`Modifier::Super`), separate from `cmd`, which stays ctrl off macOS.
- The system prompt names the shortcuts of the OS it runs on (Spotlight on macOS, the win key on Windows, super on Linux).
- The Linux kill switch reads the X11 keymap through xcb, looking up the Escape keycode. Wayland sessions refuse, since Wayland does not let clients read global key state. Use `--no-kill-switch` there.

Still open, and needing a Windows 11 machine and a Linux desktop:
- Verified live runs of capture, input and the kill switch.
- Background mode with UI Automation and AT-SPI.
- Benchmark checks (they use AppleScript).
- A Wayland kill switch through the global shortcuts portal.

**Later**
MCP server mode, ScreenCaptureKit dirty rects, crop and zoom tool, overlay for annotations.

## 8. Performance targets (M1, Apple Silicon, 1440p)

| Stage | Target |
|---|---|
| diff | < 1 ms |
| encode | < 15 ms |
| action execute | < 5 ms |
| engine overhead, frame settled to bytes on the wire | < 25 ms |

## 9. Conventions

- Rust stable, `cargo fmt`, `cargo clippy -D warnings` clean.
- Comments explain why, not what. No banner comments.
- Commits: short, imperative, no prefixes (`add tile differ`, `fix retina mapping`).
- Errors: `thiserror` in core, `anyhow` in the binary.
- No `unsafe` outside platform backends.
