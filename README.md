<p align="center">
  <img src="assets/logo.svg" width="168" alt="AI Island logo">
</p>

<h1 align="center">AI Island · 灵动岛</h1>

<p align="center">同时开着一堆 coding agent？让它们住在屏幕顶上的一颗小岛里。<br>
谁在等你、谁在干活、谁已经做完，看一眼就知道，点一下就回到那个对话。</p>

<p align="center"><a href="README.en.md">English</a></p>

---

## 它做什么

- **收起**：屏幕顶部中间一颗黑色胶囊，显示最需要你的那个项目。
- **叫你**：某个 agent 停下来要你批准或回答问题时，胶囊弹开两行，小豆子跳三下，头顶冒个「!」。
- **展开**：按项目分组，等你 → 在跑 → 可以收了 → 空闲。每个对话一行：小豆子、对话标题、哪家 AI。
- **详情**：它停在哪、最后说了什么，下面一个「前往」，直接打开那个对话。
- **随手记**：每个项目底下记一笔要干的事，拖来拖去换项目，拖到底部删掉。

小豆子的动作就是状态：蹦跳是在干活，眼睛左右看是在想，头顶「!」是在等你，闭眼冒「z」是做完了，挥手走掉是你看过了。

身体颜色是哪家 AI：Claude 橙、Codex 蓝、Antigravity 紫、DeepSeek 青绿；项目标题前的色点是项目自己的颜色。

## 装上

**直接用**：在 [Releases](https://github.com/Takamatsu-Hikaru/AI-island/releases) 下载 `AI-island-windows-x64.zip`，解压后运行：

```powershell
.\island.exe install
```

它会把程序放进 `%LOCALAPPDATA%\AgentIsland\bin`，给 Claude Code 和 Codex 配好 hook，装上「接入灵动岛」skill，再加一个登录自启。然后打开一次 `%LOCALAPPDATA%\AgentIsland\bin\agent-island-desktop.exe`，岛就出现在屏幕顶上了。

**从源码编译**（需要 Rust 和 Node）：

```powershell
cd apps/desktop; npm ci; npm run build; cd ../..
cargo build --release --workspace
.\target\release\island.exe install
```

## 接入一个对话

在任何一个 Claude Code / Codex / Antigravity 对话里说一句：

> 接入灵动岛，这是 xxx 项目

agent 会自己把**这个对话**登记到那个项目：新项目它会读 README 写一句简介、挑一个没人用的颜色，然后跑一遍自检。之后这个对话的状态就会一直出现在岛上。

想手动来也行：

```powershell
island projects                              # 已登记的项目
island register D:\code\billing --desc "收费后台"
island bind billing --title "重构结算模块"    # 把当前对话绑到项目
island sessions                              # 最近 24 小时见过的对话
island report --title "开始写测试"            # 更新这个对话在干啥
island doctor --project billing              # 自检
```

## 支持哪些

| | 等你 | 在跑 | 做完 | 前往 |
|---|:-:|:-:|:-:|---|
| Claude Code（终端 / VS Code） | ✓ | ✓ | ✓ | 直接打开那个对话标签 |
| Codex（CLI / 桌面版） | ✓ | ✓ | ✓ | 桌面版打开 thread，CLI 回到终端或 `codex resume` |
| Antigravity | ✓ | ✓ | ✓ | 切到 Antigravity 窗口 |
| DeepSeek Harness | ✓ | ✓ | ✓ | 回到终端 |
| herdr / Orca | ✓ | ✓ | ✓ | 回到窗口 |
| 其他任何工具 | `island report` 或 `POST /v1/event` 自己推 |||

Codex 派出去的审查线程不显示；一个 agent 用 `codex exec` 派的活，挂在派活的那个对话下面。

## 快捷键

- `Ctrl + Alt + Space`：展开 / 收起
- 展开时 `↑` `↓` 选项目，`Enter` 进详情，`Esc` 收起
- 详情里 `↑` `↓` 换对话，`Enter` 前往
- 右键项目卡片：改名、换颜色、移出；右键岛：昼夜切换
- 连点 5 下昼夜按钮，小豆子会换上小配饰

## 远程机器上的任务

ssh 时带一个反向端口，把本机 `~/.agent-island/token` 里的口令带过去，远端脚本在关键节点喊一声：

```bash
ssh -R 19876:127.0.0.1:19876 my-gpu-box
export AGENT_ISLAND_TOKEN=<本机 ~/.agent-island/token 的内容>
bash remote-report.sh train codex wait "loss 炸了，过来看看" gpu-box   # train 是项目 id
```

## 它是怎么工作的

- Claude Code 的 hook、Codex 的 notify 主动推事件；再加上对各家会话文件的系统级文件监听（`ReadDirectoryChangesW`）。不轮询，空闲时几乎不占 CPU。
- 后台服务只听 `127.0.0.1`，状态和 todo 都存在 `~/.agent-island/`。
- 关掉灵动岛，所有 agent 照常干活；`island uninstall` 把 hook 和配置原样还原。

```text
crates/island-core/   状态机、各家适配、文件监听、本地服务、安装、跳转
crates/island-cli/    island.exe：命令行和 hook
apps/desktop/         Tauri v2 + React 的岛本体
skills/               「接入灵动岛」skill
scripts/              远程上报脚本、logo 生成
```

## License

MIT
