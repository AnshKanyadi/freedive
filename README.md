# freedive

Real-time computer use for any model. freedive watches your screen, sends the model the right frame at the right moment, and turns its tool calls into mouse and keyboard input with a few milliseconds of overhead.

Think OpenAI's Skydive, but open source, model agnostic, and with your sensitive windows blacked out before anything leaves your machine.

```
$ freedive run --mask 1Password --mask Messages
connecting to gemini-3.1-flash-live-preview ...
[ready]
> open a new safari tab and search for the weather in amherst
  -> press cmd+t (0.4 ms)
  -> type "weather amherst" (3.1 ms)
  -> press enter (0.3 ms)
model: It's 28 degrees and snowing in Amherst.
[done] searched for the weather
```

## Why it's fast

Most computer-use agents run a loop: screenshot, upload, wait, click, repeat. Streaming model APIs take individual frames (Gemini Live takes about one per second), so speed comes from picking the right frame and the right moment to send it:

- **Event driven frames.** Nothing is sent on a timer. A frame goes out when the screen changed and then stopped changing. Static screen, zero frames.
- **Post-action priority.** The first settled frame after an action is the one the model is waiting for, so it goes out the moment the rate limit allows.
- **Latest only.** If anything downstream is slow, stale frames are dropped. The model never reacts to the past.
- **Cheap change detection.** 32x32 tile diff with whole-row early exit.
- **Push based capture.** ScreenCaptureKit on macOS and DXGI on Windows deliver frames only when pixels change, downscaled by the compositor.

## Engine overhead

`freedive bench` drives the full pipeline with a synthetic screen and a scripted model, so the numbers are pure engine cost.

2560x1440 source, 2 core cloud VM:

| stage | p50 | p99 |
|---|---|---|
| diff | 1.4 ms | 2.1 ms |
| encode (to 1280 px JPEG) | 12.5 ms | 20.8 ms |
| settled frame to wire | 14.2 ms | 20.9 ms |
| execute action | < 0.1 ms | < 0.1 ms |

Run it on your machine: `cargo run --release -- bench`

## Install

```
git clone https://github.com/AnshKanyadi/freedive
cd freedive
cargo build --release
./target/release/freedive doctor
```

macOS needs Screen Recording and Accessibility permission for your terminal (System Settings > Privacy & Security). `doctor` tells you what is missing.

Windows and Linux build and pass the tests in CI, but have not been tried on a real desktop yet. On Linux, install the development packages listed in `.github/workflows/ci.yml` first. The double Escape kill switch on Linux works in X11 sessions only. Background mode (`--app`) and the benchmark checks are macOS only.

## Use

```
export GEMINI_API_KEY=...
freedive run                         # type requests in the terminal
freedive run --mask "1Password"      # black out an app's windows
freedive run --monitor 1             # pick a monitor (see doctor)
freedive capture-test                # how fast can this machine capture and encode
freedive bench                       # engine overhead with a fake model
```

## Menu bar

```
freedive tray
```

Puts an icon in the menu bar. Choose New request to type one, or Listen to talk. Actions that need your approval pop up an Allow or Deny prompt. Stop ends the current request, and double Escape still works.

## Models

Pick one with `--model provider:model` (or `FREEDIVE_MODEL`):

```
freedive run --model gemini-live                          # default, Gemini Live streaming
freedive run --model gemini:gemini-3-flash-preview        # Gemini, one request per step
freedive run --model openai:<model>                       # OPENAI_API_KEY
freedive run --model openai-realtime:gpt-realtime-2       # OPENAI_API_KEY
freedive run --model anthropic:<model>                    # ANTHROPIC_API_KEY
freedive run --model openrouter:<vendor/model>            # OPENROUTER_API_KEY
freedive run --model ollama:qwen2.5vl:7b                  # local, no key
freedive run --model openai-compatible:<model> --base-url http://host:port/v1
```

The model needs to accept images. Tested end to end so far: `gemini-live`. The `gemini` step adapter has been checked against the live API outside freedive. The OpenAI, Realtime, Anthropic and local adapters are unit tested against the documented request and response shapes but have not been run against the live APIs yet.

While it runs:

- With `--voice`, speak instead of typing (Gemini Live). The model answers out loud. Use headphones or `--mute` if it keeps hearing itself.
- With `--app Safari`, freedive sees and controls only that app and never moves your mouse, so you can keep working in other apps (macOS).
- With `--replay`, a request that finished once is replayed next time without the model, step by step, as long as the screen matches what it looked like before. The first mismatch hands over to the model. Traces are kept in `~/.freedive/traces` and contain what was typed.
- Press Escape twice anywhere to stop the agent. Held mouse buttons are released and nothing else runs.
- Move the mouse and the agent pauses. Type to continue.
- Anything the model marks as sensitive (send, delete, buy) and shortcuts like `cmd+q` wait for you to type `y`.
- `/stats` prints latency histograms. `/quit` or Ctrl+C stops.

## Benchmarks

```
freedive bench --tasks tasks --model gemini-live --runs 3 --out bench/gemini-live.jsonl
```

Runs every task in `tasks/` on your real desktop (open apps and web pages only), checks the end state and prints pass rate and latency. Leave the machine alone while it runs. Double Escape stops it. The first run asks for permission to control Safari, Finder and System Events, which the checks use.

`freedive bench` without `--tasks` measures engine overhead alone, with synthetic frames and a mock model.

## Layout

```
crates/core   diffing, pacing, encoding, actions, engine. No platform code, fully tested.
crates/cli    xcap capture, enigo input, cpal audio, model adapters, CLI.
```

See [SPEC.md](SPEC.md) for the design and roadmap.

## License

MIT
