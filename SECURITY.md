# Security

freedive controls your mouse and keyboard and sends screenshots to the model you choose. Please report anything that could make it act without the user's consent, leak masked windows or API keys, or escape the kill switch.

Report privately through GitHub's "Report a vulnerability" button on the Security tab, not in a public issue. You should get a reply within a few days.

## What freedive does to keep you safe

- Escape twice stops every run, from any app.
- Actions the model marks as sensitive, and dangerous shortcuts such as `cmd+q` or `cmd+delete`, wait for a yes from you.
- Moving the mouse or typing yourself pauses the model until you ask again.
- Windows you list with `--mask` are blacked out before a frame leaves your machine.
- API keys are read from the environment and never written to logs, reports or traces.
