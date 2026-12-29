---
name: agent-island
description: 用户要把当前对话接入、登记到灵动岛，指定对话归属，或隐藏、显示整座灵动岛时使用。
---

# 接入 Agent 灵动岛

隐藏或显示时只需运行下文的显隐命令。以下接入步骤仅用于用户要求绑定时。对话和项目可以位于不同目录。以用户指定的项目为准，不凭最近修改时间选择别的会话。

1. 已知项目 ID 或新项目的真实根目录时，直接运行一次 `"%LOCALAPPDATA%/AgentIsland/bin/island.exe" bind "<项目 ID 或完整路径>" --harness <当前工具> --json`。用 PowerShell 时在带引号的程序路径前加 `&`。传路径即可自动登记，保留原有项目和标题。仅在需要设定或修改对话标题时追加 `--title "一句话"`。
2. 工具名为 `codex`、`claude`、`antigravity` 或 `deepseek`。已知当前会话 ID 时追加 `--session <ID>`。项目不明确先查 `projects --json`。自动识别失败可查 `sessions --json`，仍有多项可能时请用户选择。
3. 按结果回一句。若 `offline=true`，告知绑定已保存、岛未运行。若 `visible=true`，告知已接到哪个项目、当前可见。其余成功结果告知已绑定、待下次活动。不要用 `promoted` 判断是否可见。只有首次安装或排障才使用 `doctor --project <项目 ID>`，无需每次自检。

需要改标题时使用 `report --title "新的简述"`。用户要求整岛显隐时运行 `"%LOCALAPPDATA%/AgentIsland/bin/island.exe" hide` 或将最后一个参数换成 `show`，不会影响绑定。
