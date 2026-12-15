# Contributing

Thanks for taking a look. Bug reports, benchmark results from your machine and small focused pull requests are all welcome.

## Build and test

```
cargo build --release
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

All four must pass before a pull request is merged. CI runs them on macOS, Windows and Linux.

`freedive-core` (in `crates/core`) is pure logic with no OS access, so most changes can be tested there with synthetic screens and scripted models. Platform code lives in `crates/cli/src/native.rs` and `crates/cli/src/background.rs`.

## Ground rules

- Keep the hot path cheap. Reuse buffers instead of allocating per frame, never hold a lock across an `.await`, and never block the tokio runtime (use `spawn_blocking` or a thread).
- Add a test with every fix. If the bug needed a real screen to show up, describe how you reproduced it in the pull request.
- Comments explain why, not what.
- `SPEC.md` describes the design and milestones. Update it when a change alters behavior.

## Real task benchmarks

`freedive bench --tasks tasks` drives your real desktop. Only add tasks that are harmless to repeat: opening apps, pages and folders. Never add tasks that send messages, delete files, buy things or change settings. Each task needs a `[check]` so a model that claims success without doing the work is caught.

## Commit messages

A few lowercase words in the imperative, such as `fix retina mapping` or `add tile differ`.

## Releasing

1. Bump `version` in `Cargo.toml` and add a section for it to `CHANGELOG.md`.
2. Tag and push: `git tag v0.1.0 && git push origin v0.1.0`.
3. The release workflow builds a universal macOS binary and opens a draft release with the changelog section as notes. Check it, then publish.

The binary is signed and notarized when these repository secrets are set: `MACOS_CERTIFICATE` (a base64 Developer ID Application `.p12`), `MACOS_CERTIFICATE_PASSWORD`, and an App Store Connect API key as `APPLE_API_KEY` (base64 `.p8`), `APPLE_API_KEY_ID` and `APPLE_API_ISSUER`. Without them the release is unsigned. `scripts/sign-macos.sh` does the same build, signing and notarization locally. Attach its archive to a draft release for the tag before publishing; the workflow leaves a release that already exists alone.
