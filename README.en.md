<p align="center">
  <img src="assets/logo.svg" width="168" alt="AI Island logo">
</p>

<h1 align="center">AI Island</h1>

<p align="center">Running a pile of coding agents at once? Let them live on a little island at the top of your screen.<br>
Who's waiting for you, who's working, who's done — one glance, one click back into that conversation.</p>

<p align="center"><a href="README.md">中文</a></p>

---

## What it does

- **Compact**: a black capsule at the top center of the screen showing the project that needs you most.
- **Call-out**: when an agent stops for an approval or a question, the capsule pops open, the little blob hops three times and grows a "!".
- **Expanded**: grouped by project — waiting → running → done → idle. One row per conversation: blob, conversation title, which AI.
- **Detail**: where it stopped and what it last said, plus a single **Go** button that opens that exact conversation.
- **Quick notes**: jot a todo under any project, drag it between projects, drag it to the bottom to delete.

The blob's motion is the state: hopping = working, eyes darting = thinking, "!" = waiting for you, "z" = done, waves and walks off = you've seen it.

Body color is the AI: Claude orange, Codex blue, Antigravity lavender, DeepSeek teal. The dot before a project title is the project's own color.

## Install

**Prebuilt**: grab `AI-island-windows-x64.zip` from [Releases](https://github.com/Takamatsu-Hikaru/AI-island/releases), unzip, and run:

```powershell
.\island.exe install
```

It copies itself to `%LOCALAPPDATA%\AgentIsland\bin`, wires up Claude Code hooks and Codex notify, installs the "connect to the island" skill, and adds a logon autostart. Launch `%LOCALAPPDATA%\AgentIsland\bin\agent-island-desktop.exe` once and the island appears.

**From source** (Rust + Node):

```powershell
cd apps/desktop; npm ci; npm run build; cd ../..
cargo build --release --workspace
.\target\release\island.exe install
```

## Connect a conversation

In any Claude Code / Codex / Antigravity conversation, say:

> Connect this to the island — it's the xxx project (接入灵动岛)

The agent binds **this conversation** to that project itself: for a new project it reads the README, writes a one-line description, picks an unused color and runs a self-check. From then on the conversation's state shows up on the island.

Or by hand:

```powershell
island projects
island register D:\code\billing --desc "billing backend"
island bind billing --title "refactor settlement"
island sessions
island report --title "writing tests now"
island doctor --project billing
```

## Supported

| | Waiting | Running | Done | Go |
|---|:-:|:-:|:-:|---|
| Claude Code (terminal / VS Code) | ✓ | ✓ | ✓ | opens that conversation tab |
| Codex (CLI / desktop) | ✓ | ✓ | ✓ | desktop opens the thread; CLI returns to the terminal or `codex resume` |
| Antigravity | ✓ | ✓ | ✓ | focuses Antigravity |
| DeepSeek Harness | ✓ | ✓ | ✓ | back to the terminal |
| herdr / Orca | ✓ | ✓ | ✓ | back to the window |
| Anything else | push with `island report` or `POST /v1/event` |||

Codex review threads are hidden; work an agent hands off with `codex exec` is nested under the conversation that dispatched it.

## Keys

- `Ctrl + Alt + Space`: expand / collapse
- Expanded: `↑` `↓` pick a project, `Enter` details, `Esc` collapse
- Details: `↑` `↓` switch conversation, `Enter` go
- Right-click a project card: rename, recolor, remove; right-click the island: day / night
- Tap the day/night button 5 times fast for blob accessories

## Remote jobs

Add a reverse port when you ssh in, bring the token from your local `~/.agent-island/token`, and have the remote script ping at key moments:

```bash
ssh -R 19876:127.0.0.1:19876 my-gpu-box
export AGENT_ISLAND_TOKEN=<contents of your local ~/.agent-island/token>
bash remote-report.sh train codex wait "loss exploded, come look" gpu-box   # train = project id
```

## How it works

- Claude Code hooks and Codex notify push events; OS file watching (`ReadDirectoryChangesW`) on each tool's session files fills in the rest. No polling; idle CPU is essentially zero.
- The local service listens on `127.0.0.1` only; state and todos live in `~/.agent-island/`.
- Quit the island and every agent keeps working; `island uninstall` restores your hooks and config.

## License

MIT
