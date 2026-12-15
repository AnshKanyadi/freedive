<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
    <img src="assets/logo-light.svg" alt="freedive" width="360">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/AnshKanyadi/freedive/actions/workflows/ci.yml"><img src="https://github.com/AnshKanyadi/freedive/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/macOS-tested-black?logo=apple" alt="macOS">
  <img src="https://img.shields.io/badge/Windows%20%7C%20Linux-preview-lightgrey" alt="Windows and Linux preview">
  <img src="https://img.shields.io/badge/rust-2021-orange?logo=rust" alt="Rust">
</p>

<p align="center"><b>Tell your computer what to do, by voice or text, and watch it happen.</b><br>
An open source alternative to OpenAI's Skydive. A real-time computer use engine for any vision model: about 25 ms from screen capture to the model, and 1 ms to act.</p>

---

freedive watches your screen, sends the model the right frame at the right moment, and turns its tool calls into mouse and keyboard input. It is a single Rust binary with no browser extension, no VM and no cloud of its own. Windows you mark as private are blacked out before anything leaves your machine.

```
$ freedive run
connecting to gemini-3.1-flash-live-preview ...
press Escape twice anywhere to stop the agent.

[ready]
> Open Safari and go to example.com
  -> press cmd+space (11.4 ms)
  -> type "Safari" (0.4 ms)
  -> press enter (1.0 ms)
  -> press cmd+l (39.5 ms)
  -> type "example.com" (1.2 ms)
  -> press enter (0.1 ms)
[done] Opened Safari and navigated to example.com.
```

## Highlights

- **Any model.** Gemini Live and OpenAI Realtime over streaming sockets, plus Gemini, OpenAI, Anthropic, OpenRouter and local models (Ollama, LM Studio, vLLM) one step at a time.
- **Voice for every model.** Talk instead of typing. A speech detector that adapts to the room hears a whisper and ignores the fan. Gemini Live hears you directly and answers out loud. Other models get your words through speech to text.
- **Fast.** Frames go out when the screen settles, not on a timer, and a fresh one goes out right after every action. A captured frame reaches the model adapter in about 25 ms (median on a MacBook), and actions execute in about 1 ms.
- **Replay.** A request that finished once can run again without the model, step by step, as long as the screen still matches.
- **Background mode.** Point it at one app on macOS and it works there through accessibility actions while you keep using your mouse elsewhere.
- **You stay in charge.** Escape twice stops everything. Touching the mouse pauses the agent. Sensitive actions wait for your yes.
- **Measured.** `freedive bench` runs real tasks on your desktop, checks the end state with the OS, and reports pass rate and latency.

## How it compares

<p align="center">
  <img src="assets/compare.svg" alt="freedive next to OpenAI's Skydive. Skydive is closed, inside the ChatGPT app, OpenAI models only, on a ChatGPT Pro or Business plan with a weekly cap, macOS with Windows announced. freedive is open source under MIT, runs Gemini, OpenAI, Anthropic, OpenRouter and local models on your own API keys with no cap, on macOS with Windows and Linux in preview, and can replay a finished task without the model." width="100%">
</p>

Skydive showed that computer use can feel live: the model watches your screen, hears you, and acts as you talk. freedive is that idea as an open engine. Bring any model, including one running on your own machine, pay your provider directly, and read every line of what touches your mouse and keyboard.

freedive is an independent project and is not affiliated with OpenAI.

## Install

**macOS (Apple Silicon and Intel).** Download the latest `freedive-*-macos-universal.tar.gz` from [Releases](https://github.com/AnshKanyadi/freedive/releases), then:

```
tar -xzf freedive-*-macos-universal.tar.gz
sudo mv freedive-*-macos-universal/freedive /usr/local/bin/
freedive doctor
```

The binary is signed with a Developer ID. If macOS still says it cannot verify the developer (for example on a release that has not finished notarization), clear the download flag once with `xattr -d com.apple.quarantine /usr/local/bin/freedive`.

**From source (any platform).** Needs a stable [Rust](https://rustup.rs) toolchain.

```
cargo install --locked --git https://github.com/AnshKanyadi/freedive freedive
freedive doctor
```

On Linux, install the packages listed in [ci.yml](.github/workflows/ci.yml) first.

## Quick start

On macOS, give your terminal Screen Recording and Accessibility permission (System Settings > Privacy & Security). `doctor` checks capture, input and API keys and tells you what is missing.

```
export GEMINI_API_KEY=...            # the free tier is enough to try it
freedive run                         # type requests
freedive run --voice                 # talk instead
freedive run --task "open the downloads folder in finder"
freedive tray                        # menu bar app
```

## Models

Pick one with `--model provider:model` or `FREEDIVE_MODEL`.

| Model | Flag | Key | Voice |
|---|---|---|---|
| Gemini Live (default) | `gemini-live` | `GEMINI_API_KEY` | native, with spoken replies |
| OpenAI Realtime | `openai-realtime:gpt-realtime-2` | `OPENAI_API_KEY` | speech to text |
| Gemini | `gemini:gemini-3-flash-preview` | `GEMINI_API_KEY` | speech to text |
| OpenAI | `openai:<model>` | `OPENAI_API_KEY` | speech to text |
| Anthropic | `anthropic:<model>` | `ANTHROPIC_API_KEY` | speech to text |
| OpenRouter | `openrouter:<vendor/model>` | `OPENROUTER_API_KEY` | speech to text |
| Ollama | `ollama:qwen2.5vl:7b` | none | speech to text |
| Any OpenAI compatible server | `openai-compatible:<model> --base-url http://host:port/v1` | optional | speech to text |

The model has to accept images. Speech to text uses OpenAI for OpenAI models when `OPENAI_API_KEY` is set and Gemini otherwise. Choose with `--stt gemini` or `--stt openai`.

Every adapter in this table except Anthropic, OpenRouter and the local servers has completed the real task benchmark below.

## Using it

| | |
|---|---|
| `--voice` | Talk instead of typing. Use headphones, or `--mute` to silence spoken replies. |
| `--mask 1Password` | Black out that app's windows in every frame. Repeat for more apps. |
| `--app Safari` | Background mode: see and control only that app, without moving your mouse (macOS). |
| `--replay` | Replay requests that finished before. Traces live in `~/.freedive/traces` and include typed text. |
| `--monitor 1` | Pick a display. `doctor` lists them. |
| `--task "..." --timeout 60` | Run one request and exit, for scripts. |
| `--json-events` | One JSON object per event on stdout, for building your own UI. |

While it runs, `/stats` prints latency histograms and `/quit` or Ctrl+C stops.

### Safety

- **Kill switch.** Press Escape twice, in any app, to stop the agent at once. Held mouse buttons are released.
- **Takeover.** Move the mouse and the agent pauses. Type a new request to continue.
- **Confirmation.** Anything the model marks as sensitive (sending, deleting, buying) and dangerous shortcuts like `cmd+q` wait for you to approve.
- **Masking.** Masked windows are blacked out on your machine before the frame is encoded.
- **Honest endings.** If the model says it is done right after an action that changed nothing on screen, it is told to look again.

### Menu bar

`freedive tray` puts an icon in the menu bar (or the system tray on Windows and Linux). Choose New request to type one or Listen to talk. Approvals pop up as an Allow or Deny dialog. Each request runs in its own `freedive run` process, so a crash cannot take the menu down.

## How it works

<p align="center">
  <img src="assets/architecture.svg" alt="Capture, tile differ, pacer and encoder feed the model. Tool calls flow back through the engine and executor to your desktop." width="100%">
</p>

Most computer use agents loop: screenshot, upload, wait, click, repeat. Streaming models take about one frame per second, so speed comes from sending the right frame at the right moment.

- **Event driven frames.** A frame goes out when the screen changed and then stopped changing. A still screen sends nothing.
- **The frame after an action comes first.** It is the one the model is waiting for, so it skips the queue the moment the rate limit allows.
- **Newest only.** If anything downstream is slow, stale frames are dropped. The model never reacts to the past.
- **Cheap change detection.** A 32 px tile diff that stops at the first changed row costs under a millisecond per frame.
- **Pushed capture.** ScreenCaptureKit on macOS and DXGI on Windows deliver frames as the screen changes.
- **No dead loops.** Repeating an action that changed nothing is refused, so the model has to try something else.

[SPEC.md](SPEC.md) has the full design.

## Benchmarks

`freedive bench --tasks tasks` runs real tasks on your desktop (open an app, a folder or a page, follow a link, use a site's search box) and checks the end state with the OS, so a model that says "done" without doing the work fails.

Results on a MacBook Pro (M3 Pro, macOS 26), December 2026:

<p align="center">
  <img src="assets/benchmarks.svg" alt="Tasks passed: Gemini Live 13 of 18, OpenAI Realtime 5 of 6, gpt-5.4-mini 4 of 6, Gemini 3 Flash 4 of 6. Median time from request to first action: 1.16 s, 1.26 s, 1.29 s and 2.60 s." width="100%">
</p>

| Model | Mode | Passed | Model think, p50 | Request to first action, p50 | Time per passed task, p50 |
|---|---|---|---|---|---|
| `gemini-3.1-flash-live-preview` | streaming | 13 / 18 | 691 ms | 1.16 s | 7.0 s |
| `gpt-realtime-2` | streaming | 5 / 6 | 751 ms | 1.26 s | 8.3 s |
| `gpt-5.4-mini` | step | 4 / 6 | 834 ms | 1.29 s | 8.6 s |
| `gemini-3-flash-preview` | step | 4 / 6 | 1090 ms | 2.60 s | 13.4 s |

The hardest task, following one link inside a long Wikipedia article, is where most failures happen. Both Gemini 3 Flash failures were free tier quota errors, not wrong actions.

<p align="center">
  <img src="assets/latency.svg" alt="Median time per step: frame captured to model 25 ms, model decides 691 ms, action executes 1 ms, action to next frame 508 ms." width="100%">
</p>

<p align="center">
  <img src="assets/replay.svg" alt="Replay against the model: Finder 1.3 s instead of 2.9 s, Calendar 2.8 s instead of 5.5 s, Wikipedia search 2.9 s instead of 12.0 s." width="100%">
</p>

**Replay.** With `--replay`, three of the six tasks (Finder, Calendar and the Wikipedia search) finished entirely from a saved trace on a later run, in 1.3 to 2.9 s with no model call, against 2.9 to 12 s with the model. When the screen did not match, replay handed over to the model and the task still passed.

**Engine alone.** `freedive bench` without `--tasks` drives the pipeline with a synthetic 2560x1440 screen and a scripted model. On the same machine: diff 1.9 ms, encode to a 1280 px JPEG 24 ms, frame captured to model 28 ms, action execution under 0.1 ms (p50).

Run them yourself:

```
freedive bench                                              # engine only, no model, no screen
freedive bench --tasks tasks --model gemini-live --runs 3   # real tasks, leave the machine alone
```

Double Escape stops a benchmark. The first run asks for permission to control Safari, Finder and System Events, which the checks use.

## Platforms

| | macOS | Windows | Linux |
|---|---|---|---|
| Capture, input, models, voice | tested | builds, CI | builds, CI (X11) |
| Kill switch | tested | builds, CI | X11 only |
| Menu bar or tray | tested | builds, CI | builds, CI |
| Background mode (`--app`) | tested | not yet | not yet |
| Real task benchmark checks | tested | not yet | not yet |

Windows and Linux compile and pass the test suite in CI on every push but have not been run on a real desktop yet. Reports are welcome. On Linux, install the packages listed in [ci.yml](.github/workflows/ci.yml) first.

## Project layout

```
crates/core   engine, diffing, pacing, encoding, actions, replay, audio. No OS code, fully unit tested.
crates/cli    capture, input, audio devices, model adapters, tray, benchmark harness, CLI.
tasks/        real desktop tasks for freedive bench, each with an automatic check.
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Security reports go through [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)
