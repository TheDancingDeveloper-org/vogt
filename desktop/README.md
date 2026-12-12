# Vogt Desktop (`vogt-desktop`)

A native Windows and Linux desktop client for [Vogt](../README.md) built with
[`thedancingdeveloper/fluent-gpui`](https://github.com/thedancingdeveloper/fluent-gpui)
(Fluent 2 design system on standalone GPUI v0.3.x / Rust 1.100).

## Features

- **Sessions & Oversight** — Live attention-ordered session sweep (`session.sweep`),
  activity and resource badges, live screen tail previews, approval dialog answers,
  and audited lifecycle actions (hibernate, wake, stop).
- **Work Items** — Filterable, searchable work item list (`work.list`), detailed
  inspection (`work.get`) with git/PR story, bound sessions, comments, and audited
  transitions and comments.
- **Inbox & Decisions** — Unified server-owned Inbox (`inbox.list`) with honest
  per-collector coverage status, triage actions (archive/restore, drift resolve,
  grant approve/deny), and pending Decisions (`decision.list`, `decision.answer`,
  `decision.withdraw`).
- **Live Terminal & Screen** — Native monospace `TerminalView` + `TerminalGrid`
  connected to `/api/sessions/{id}/screen` and `/api/sessions/{id}/input`, with
  keyboard capture, scrollback, copy selection, and quick prompt composer.
- **System Status & Diagnostics** — Engine operational health (`/api/status`),
  Vogt core status (`/api/vogt/status`), and collector coverage (`/api/vogt/coverage`).
- **Connection & Settings** — Credential testing (`/api/auth/check`) before
  applying, masked bearer token input, dark/light theme switcher, and an optional
  built-in Demo preview mode when no server is configured.

## Running

```bash
cd desktop
# Optional environment variables or CLI flags:
#   VOGT_URL=http://127.0.0.1:8910 VOGT_TOKEN=<token> cargo run
#   cargo run -- --url http://127.0.0.1:8910 --token <token>
#   cargo run -- --demo
cargo run
```

## Development & Tests

```bash
cd desktop
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

On memory-constrained hosts or pods, pass `CARGO_BUILD_JOBS=2`.

## Linux build prerequisites

On Debian/Ubuntu:

```bash
sudo apt-get install libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libfontconfig-dev libwayland-dev libvulkan-dev
```
