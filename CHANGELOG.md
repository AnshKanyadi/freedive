# Changelog

## 0.1.0

First public release.

- Real-time engine: event driven frames, tile differ, pacer, fresh frame after every action, refusal of repeated actions that change nothing.
- Models: Gemini Live, OpenAI Realtime, Gemini, OpenAI and any OpenAI compatible server (Ollama, LM Studio, vLLM), Anthropic.
- Voice input for every model, with an adaptive speech detector that hears whispers. Spoken replies on Gemini Live.
- Replay of finished requests without the model, guarded by screen fingerprints.
- Background mode: drive one macOS app without taking over the mouse.
- Menu bar app on macOS, tray icon on Windows and Linux.
- Kill switch (Escape twice), confirmation for risky actions, window masking.
- `freedive bench` for engine overhead and for real tasks with automatic checks.
