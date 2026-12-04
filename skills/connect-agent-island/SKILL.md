---
name: agent-island
description: 当用户说"接入灵动岛"或需要把当前对话接入/登记到 Agent 灵动岛的某个项目时使用。
---

# 接入 Agent 灵动岛

把**当前对话**登记到用户指定的项目（不依赖 PATH，使用 `%LOCALAPPDATA%\AgentIsland\bin\island.exe`）：

1. 先看已有项目：
   `"%LOCALAPPDATA%\AgentIsland\bin\island.exe" projects`
2. 按用户的话判断当前对话属于哪个项目：
   - 属于已有项目：记住它的 `<项目id>`。
   - 是新项目：读该目录的 README，写一句不超过 12 个字的描述，再登记（不指定颜色，由灵动岛自动挑未占用的）：
     `"%LOCALAPPDATA%\AgentIsland\bin\island.exe" register <项目路径> --desc "<不超过12字的描述>"`
3. 把当前对话绑定到该项目，并写一句当前在干啥：
   `"%LOCALAPPDATA%\AgentIsland\bin\island.exe" bind <项目id或路径> --title "<这个对话在干啥，一句话>"`
   （若环境未自动识别会话 ID，先运行 `island sessions` 查看最近 24 小时的会话，再传 `--session <id>`。）
4. 运行自检，并只回复用户一句话结果：
   `"%LOCALAPPDATA%\AgentIsland\bin\island.exe" doctor --project <项目id或路径>`

后续对话任务变化时，可更新一句话摘要：
`"%LOCALAPPDATA%\AgentIsland\bin\island.exe" report --title "<现在在干啥>"`
