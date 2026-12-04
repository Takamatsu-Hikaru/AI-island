# Changelog

## 0.2.1 — 2026-12-04

First public release (Windows).

- Top-of-screen island: compact capsule, call-out banner, expanded project list, per-conversation details, quick notes with drag and drop, day/night, keyboard navigation.
- Conversations are bound to projects by the agent itself ("接入灵动岛"), with `island bind / sessions / projects / report`.
- State from Claude Code hooks, Codex notify and OS file watching of Claude Code, Codex, Antigravity and DeepSeek Harness sessions; herdr and Orca adapters; generic `island report` / `POST /v1/event`.
- Codex review threads hidden; `codex exec` work nested under the dispatching conversation.
- "Go" opens the exact conversation (VS Code Claude tab, Codex thread, terminal / resume), with a flying-dot and window-outline cue.
- Fixed install dir, logon autostart, single instance, local-only token-protected service, fast cold start with background recovery.
