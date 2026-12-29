use anyhow::Result;
use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use island_core::adapters::{claude, codex, herdr_orca};
use island_core::doctor::run_doctor_with_harness;
use island_core::http_client::{
    delete_fast, get_json_fast, is_daemon_pid_alive, patch_json_fast, post_json_fast,
    post_json_hook_fast, read_daemon_port, DEFAULT_DAEMON_PORT,
};
use island_core::installer::{
    default_install_bin_dir, install_agent_skills, install_binaries, install_claude_hooks,
    install_codex_notify, install_scheduled_task, load_codex_notify_chain,
    resolve_windowsapps_exe, uninstall_agent_skills, uninstall_claude_hooks,
    uninstall_codex_notify, uninstall_scheduled_task, DEFAULT_SCHEDULED_TASK_NAME,
};
use island_core::model::*;
use island_core::paths::island_home;
use island_core::server::start_daemon;
use island_core::store::IslandStore;
use island_core::win_jump::{capture_current_terminal, capture_current_terminal_env_only};
use serde_json::json;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Parser)]
#[command(name = "island", version, about = "Agent Island — attention manager CLI & hook runner")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Fast, non-blocking hook entrypoint called by coding agent harnesses (<50ms)
    Hook {
        #[command(subcommand)]
        harness: HookHarness,
    },
    /// Hide the island without stopping monitoring
    Hide,
    /// Restore the island without toggling expansion
    Show,
    /// Bind the current (or specified) agent conversation session to a project
    Bind {
        /// Registered project ID or directory path (auto-registers path if new)
        target: String,
        /// One-sentence summary of what this conversation is doing
        #[arg(long)]
        title: Option<String>,
        /// Explicit session/conversation ID (auto-detected from env or Codex rollout if omitted)
        #[arg(long)]
        session: Option<String>,
        /// Harness name: claude | codex | antigravity | deepseek
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Remove binding for the current (or specified) agent conversation session
    Unbind {
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List sessions seen in the last 24 hours (bound and unbound)
    Sessions {
        #[arg(long)]
        json: bool,
    },
    /// List registered projects
    Projects {
        #[arg(long)]
        json: bool,
    },
    /// Report an agent status event or update the current session's one-line title
    Report {
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, value_enum)]
        mode: Option<CliMode>,
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        short: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        parent: Option<String>,
        #[arg(long)]
        subagent_done: bool,
        #[arg(long)]
        remote_host: Option<String>,
    },
    /// Register a project directory with Agent Island
    Register {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        desc: Option<String>,
        #[arg(long)]
        color: Option<String>,
        #[arg(long, default_value = "claude")]
        harness: String,
    },
    /// Remove a project from Agent Island
    Unregister {
        target: String,
    },
    /// Idempotently install binaries, hooks, scheduled task, and agent skills without overwriting user configs
    Install {
        #[arg(long)]
        config_root: Option<PathBuf>,
        /// Target bin directory for fixed install (default: %LOCALAPPDATA%\AgentIsland\bin)
        #[arg(long)]
        install_dir: Option<PathBuf>,
        #[arg(long)]
        no_claude: bool,
        #[arg(long)]
        no_codex: bool,
        #[arg(long)]
        no_skill: bool,
        #[arg(long)]
        no_autostart: bool,
    },
    /// Cleanly remove Agent Island hooks, skills, and scheduled task, restoring previous configs
    Uninstall {
        #[arg(long)]
        config_root: Option<PathBuf>,
        #[arg(long)]
        no_autostart: bool,
    },
    /// Verify daemon, hooks, project registration, and event roundtrip
    Doctor {
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long)]
        config_root: Option<PathBuf>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Manage todos from CLI or coding agents
    Todo {
        #[command(subcommand)]
        action: TodoAction,
    },
    /// Print current Agent Island status
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Replay historical session files/directories through adapters and print state timelines
    Replay {
        /// File or directory to replay (Claude .jsonl, Codex rollout-*.jsonl, Antigravity transcript.jsonl, DSH .zstd)
        path: PathBuf,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run standalone headless daemon (desktop app also embeds this automatically)
    Daemon {
        #[arg(long, default_value_t = DEFAULT_DAEMON_PORT)]
        port: u16,
    },
}

#[derive(Subcommand)]
enum HookHarness {
    /// Claude Code hook receiver (reads JSON from stdin; always exits 0)
    Claude {
        event: String,
        #[arg(long = "agent-island-hook", hide = true)]
        _marker: bool,
    },
    /// Codex notify receiver (reads JSON from trailing arg; chains original notify; always exits 0)
    Codex {
        #[arg(long = "agent-island-hook", hide = true)]
        _marker: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Herdr JSON event receiver (stdin)
    Herdr,
    /// Orca JSON event receiver (stdin)
    Orca,
}

#[derive(Subcommand)]
enum TodoAction {
    List,
    Add {
        text: String,
        #[arg(long)]
        project: Option<String>,
    },
    Toggle {
        id: String,
    },
    Rm {
        id: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CliMode {
    Hop,
    Think,
    Wait,
    Sleep,
    Uncertain,
    Disconnected,
}

impl From<CliMode> for AgentMode {
    fn from(m: CliMode) -> Self {
        match m {
            CliMode::Hop => AgentMode::Hop,
            CliMode::Think => AgentMode::Think,
            CliMode::Wait => AgentMode::Wait,
            CliMode::Sleep => AgentMode::Sleep,
            CliMode::Uncertain => AgentMode::Uncertain,
            CliMode::Disconnected => AgentMode::Disconnected,
        }
    }
}

fn main() {
    // Fast-path & fail-open guarantee for hooks:
    // Bypass clap parser construction on hot `island hook claude <Event>` invocations,
    // and NEVER exit with code 2 (which blocks Claude Code tool calls!).
    let mut raw_args = std::env::args();
    let _bin = raw_args.next();
    let arg1 = raw_args.next();
    if arg1.as_deref() == Some("hook") {
        if let Some(sub) = raw_args.next() {
            match sub.as_str() {
                "claude" => {
                    if let Some(ev) = raw_args.next() {
                        if !ev.starts_with('-') {
                            let _ = handle_hook(HookHarness::Claude {
                                event: ev,
                                _marker: true,
                            });
                            return;
                        }
                    }
                    return;
                }
                "codex" => {
                    let args: Vec<String> = raw_args
                        .filter(|a| a != "--agent-island-hook")
                        .collect();
                    let _ = handle_hook(HookHarness::Codex {
                        _marker: true,
                        args,
                    });
                    return;
                }
                "herdr" => {
                    let _ = handle_hook(HookHarness::Herdr);
                    return;
                }
                "orca" => {
                    let _ = handle_hook(HookHarness::Orca);
                    return;
                }
                _ => return,
            }
        }
        return;
    }

    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            e.exit();
        }
    };
    match cli.command {
        // Hooks MUST NEVER block or exit non-zero!
        Commands::Hook { harness } => {
            let _ = handle_hook(harness);
        }
        other => {
            if let Err(e) = run_command(other) {
                eprintln!("error: {:#}", e);
                std::process::exit(1);
            }
        }
    }
}

fn read_stdin_capped(max_bytes: u64) -> String {
    let mut buf = String::new();
    let _ = std::io::stdin().take(max_bytes).read_to_string(&mut buf);
    buf
}

fn handle_hook(harness: HookHarness) -> Result<()> {
    let home = island_home();
    let daemon_up = is_daemon_pid_alive(&home);
    let port = read_daemon_port(&home);

    match harness {
        HookHarness::Claude { event, .. } => {
            if !daemon_up {
                return Ok(());
            }
            let buf = read_stdin_capped(256 * 1024);
            let term = if matches!(event.as_str(), "PreToolUse" | "PostToolUse") {
                capture_current_terminal_env_only()
            } else {
                capture_current_terminal()
            };
            if let Some(ev) = claude::parse_hook_payload(Some(&event), &buf, Some(term)) {
                let _ = post_json_hook_fast(&home, port, "/v1/event", &ev, 35);
            }
        }
        HookHarness::Codex { args, .. } => {
            // 1. Always forward to original Codex notify command (detached, non-blocking) even if island is closed
            //    Auto-resolves versioned WindowsApps paths if Codex desktop app upgraded!
            if let Some(chain) = load_codex_notify_chain(&home) {
                if let Some((prog, fixed_args)) = chain.split_first() {
                    let resolved_prog = resolve_windowsapps_exe(prog);
                    let _ = Command::new(resolved_prog)
                        .args(fixed_args)
                        .args(&args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn();
                }
            }
            if !daemon_up {
                return Ok(());
            }
            // 2. Parse trailing JSON arg and notify island (<35ms timeout)
            if let Some(raw_json) = args.iter().rev().find(|a| a.trim_start().starts_with('{')) {
                let term = capture_current_terminal();
                if let Some(ev) = codex::parse_notify_payload(raw_json, Some(term)) {
                    let _ = post_json_hook_fast(&home, port, "/v1/event", &ev, 35);
                }
            }
        }
        HookHarness::Herdr => {
            if !daemon_up {
                return Ok(());
            }
            let buf = read_stdin_capped(256 * 1024);
            for ev in herdr_orca::parse_herdr_events(&buf) {
                let _ = post_json_hook_fast(&home, port, "/v1/event", &ev, 35);
            }
        }
        HookHarness::Orca => {
            if !daemon_up {
                return Ok(());
            }
            let buf = read_stdin_capped(256 * 1024);
            for ev in herdr_orca::parse_orca_events(&buf) {
                let _ = post_json_hook_fast(&home, port, "/v1/event", &ev, 35);
            }
        }
    }
    Ok(())
}

fn run_command(cmd: Commands) -> Result<()> {
    let home = island_home();
    let port = read_daemon_port(&home);

    match cmd {
        Commands::Hook { .. } => unreachable!(),
        Commands::Hide | Commands::Show => {
            let action = if matches!(cmd, Commands::Hide) { "hide" } else { "show" };
            post_json_fast(port, &format!("/v1/window/{action}"), &json!({}), 600)
                .map_err(|e| anyhow::anyhow!("桌面端未响应 ({e})"))?;
        }
        Commands::Bind {
            target,
            title,
            session,
            harness,
            json: as_json,
        } => {
            let (session_id, detected_harness) = detect_current_session(session, harness)?;
            let target_resolved = resolve_project_arg_for_bind(&target);
            let req = BindSessionRequest {
                project: target_resolved,
                session_id,
                harness: detected_harness,
                title,
            };
            let online = is_daemon_pid_alive(&home);
            match post_json_fast(port, "/v1/bind", &req, if online { 3000 } else { 150 }) {
                Ok(body) => {
                    if as_json {
                        println!("{}", body);
                    } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
                        println!(
                            "已绑定到 {}（{}），{}",
                            v["project"]["name"].as_str().unwrap_or(&req.project),
                            req.harness,
                            if v["visible"] == true { "当前已显示" } else { "等待下次活动" }
                        );
                    } else {
                        println!("{}", body);
                    }
                }
                // Do not turn a rejected or slow online request into a competing disk write.
                Err(e) if e.starts_with("unexpected HTTP")
                    || (online && get_json_fast::<serde_json::Value>(port, "/health", 500).is_ok()) => {
                    anyhow::bail!("接入未确认，请检查项目 ID 或路径及当前会话 ({e})");
                }
                Err(_) => {
                    let mut store = IslandStore::load(home, port)?;
                    let res = store.bind_session(req)?;
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "ok": true,
                                "offline": true,
                                "visible": false,
                                "binding": res.binding,
                                "project": res.project,
                                "project_created": res.project_created,
                                "promoted": res.promoted
                            }))?
                        );
                    } else {
                        println!(
                            "已绑定到 {}（{}），桌面端未运行", res.project.name, res.binding.harness
                        );
                    }
                }
            }
        }
        Commands::Unbind {
            session,
            harness,
            json: as_json,
        } => {
            let (session_id, detected_harness) = detect_current_session(session, harness.clone())?;
            let req = UnbindSessionRequest {
                session_id: session_id.clone(),
                harness: harness.or(Some(detected_harness)),
            };
            match post_json_fast(port, "/v1/unbind", &req, 600) {
                Ok(body) => {
                    if as_json {
                        println!("{}", body);
                    } else {
                        println!("unbound {}", session_id);
                    }
                }
                Err(_) => {
                    let mut store = IslandStore::load(home, port)?;
                    let removed = store.unbind_session(&req.session_id, req.harness.as_deref())?;
                    if as_json {
                        println!("{}", json!({ "ok": true, "removed": removed, "offline": true }));
                    } else {
                        println!("unbound {} (removed={}, offline)", session_id, removed);
                    }
                }
            }
        }
        Commands::Sessions { json: as_json } => {
            let list: Vec<SessionSummary> =
                if let Ok(v) = get_json_fast::<Vec<SessionSummary>>(port, "/v1/sessions", 500) {
                    v
                } else {
                    let mut store = IslandStore::load(home, port)?;
                    store.list_sessions(Utc::now())
                };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("(no sessions seen in the last 24 hours)");
            } else {
                for s in &list {
                    let proj = s
                        .project_id
                        .as_deref()
                        .unwrap_or("-");
                    let cwd = s.cwd.as_deref().unwrap_or("-");
                    println!(
                        "{}\t{}\t{:?}\t{}\t{}\t{}",
                        s.harness, s.session_id, s.mode, proj, s.title, cwd
                    );
                }
            }
        }
        Commands::Projects { json: as_json } => {
            let list: Vec<Project> =
                if let Ok(v) = get_json_fast::<Vec<Project>>(port, "/v1/projects", 500) {
                    v
                } else {
                    let store = IslandStore::load(home, port)?;
                    store.projects().to_vec()
                };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("(no projects registered)");
            } else {
                for p in &list {
                    println!("{}\t{}\t{}\t{}\t{}", p.id, p.name, p.desc, p.color, p.path);
                }
            }
        }
        Commands::Report {
            title,
            project,
            harness,
            mode,
            summary,
            short,
            session,
            parent,
            subagent_done,
            remote_host,
        } => {
            // Lightweight title-only update: `island report --title "..."`
            if let Some(ref title_text) = title {
                if mode.is_none() && summary.is_none() {
                    let (sid, det_harness) =
                        detect_current_session(session.clone(), harness.clone())?;
                    let req = UpdateSessionTitleRequest {
                        session_id: sid.clone(),
                        harness: Some(det_harness),
                        title: title_text.clone(),
                    };
                    match post_json_fast(port, "/v1/sessions/title", &req, 500) {
                        Ok(resp) => println!("{}", resp),
                        Err(_) => {
                            let mut store = IslandStore::load(home, port)?;
                            let updated = store.update_session_title(
                                &req.session_id,
                                req.harness.as_deref(),
                                &req.title,
                            )?;
                            println!(
                                "{}",
                                json!({ "ok": true, "updated": updated, "offline": true })
                            );
                        }
                    }
                    return Ok(());
                }
            }

            let project = project
                .ok_or_else(|| anyhow::anyhow!("--project is required when reporting status (or pass --title alone to update title)"))?;
            let harness = harness
                .ok_or_else(|| anyhow::anyhow!("--harness is required when reporting status"))?;
            let mode = mode
                .ok_or_else(|| anyhow::anyhow!("--mode is required when reporting status"))?;
            let summary = summary
                .ok_or_else(|| anyhow::anyhow!("--summary is required when reporting status"))?;

            let term = if remote_host.is_none() {
                Some(capture_current_terminal())
            } else {
                None
            };
            let is_path = project.contains('/') || project.contains('\\') || project.contains(':');
            let sid = session.unwrap_or_else(|| format!("{}-cli", harness));
            let ev = AttentionEvent {
                session_id: sid.clone(),
                project_id: if is_path { None } else { Some(project.clone()) },
                cwd: if is_path { Some(project) } else { None },
                harness: harness.clone(),
                mode: mode.into(),
                short,
                label: Some(summary.clone()),
                traj_text: Some(summary),
                parent_session_id: parent,
                subagent_done,
                terminal: term,
                source: Some(if remote_host.is_some() {
                    "remote".to_string()
                } else {
                    "cli".to_string()
                }),
                remote_host,
                title_hint: title.clone(),
                title_priority: if title.is_some() { TITLE_PRIORITY_BIND } else { 0 },
                last_message: None,
                metadata_only: false,
                is_executor: false,
                timestamp: Utc::now(),
            };
            match post_json_fast(port, "/v1/event", &ev, 500) {
                Ok(resp) => {
                    if let Some(title_text) = title {
                        let _ = post_json_fast(
                            port,
                            "/v1/sessions/title",
                            &UpdateSessionTitleRequest {
                                session_id: sid,
                                harness: Some(harness),
                                title: title_text,
                            },
                            500,
                        );
                    }
                    println!("{}", resp);
                }
                Err(_) => {
                    // Fallback: persist into local store so event is not lost when daemon restarts
                    let mut store = IslandStore::load(home, port)?;
                    let accepted = store.apply_event(ev);
                    if let Some(title_text) = title {
                        let _ = store.update_session_title(&sid, Some(&harness), &title_text);
                    }
                    println!("{}", json!({ "ok": true, "accepted": accepted, "offline": true }));
                }
            }
        }
        Commands::Register {
            path,
            name,
            desc,
            color,
            harness,
        } => {
            let abs = std::fs::canonicalize(&path).unwrap_or(path);
            let abs_str = abs
                .to_string_lossy()
                .strip_prefix(r"\\?\")
                .unwrap_or(&abs.to_string_lossy())
                .to_string();
            let req = RegisterProjectRequest {
                path: abs_str.clone(),
                name,
                desc,
                color,
                harness: Some(harness.clone()),
            };

            // Send "joining" theater banner if daemon is alive
            let proj_label = req
                .name
                .clone()
                .unwrap_or_else(|| island_core::paths::infer_project_name(&abs));
            let _ = post_json_fast(
                port,
                "/v1/join",
                &Some(JoinBanner {
                    project_id: proj_label.to_ascii_lowercase(),
                    name: proj_label,
                    desc: req.desc.clone().unwrap_or_default(),
                    color: req.color.clone().unwrap_or_else(|| "#64D2FF".to_string()),
                    creature: known_harness_color(&harness).unwrap_or("#E8906B").to_string(),
                    phase: JoinPhase::Joining,
                    reason: None,
                    project_path: Some(abs_str.clone()),
                    config_path: None,
                    doctor_step: None,
                    updated_at: Utc::now(),
                }),
                250,
            );

            match post_json_fast(port, "/v1/projects/register", &req, 600) {
                Ok(body) => println!("{}", body),
                Err(_) => {
                    let mut store = IslandStore::load(home, port)?;
                    let (project, created) = store.register_project(req)?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "ok": true,
                            "created": created,
                            "offline": true,
                            "project": project
                        }))?
                    );
                }
            }
        }
        Commands::Unregister { target } => {
            let url = format!("/v1/projects/{}", target);
            if let Ok(resp) = delete_fast(port, &url, 500) {
                println!("{}", resp);
            } else {
                let mut store = IslandStore::load(home, port)?;
                let removed = store.remove_project(&target)?;
                println!("{}", json!({ "ok": true, "removed": removed, "offline": true }));
            }
        }
        Commands::Install {
            config_root,
            install_dir,
            no_claude,
            no_codex,
            no_skill,
            no_autostart,
        } => {
            let root = resolve_config_root(config_root);
            let current_exe = std::env::current_exe()?;
            let bin_dir = install_dir.unwrap_or_else(default_install_bin_dir);
            let (installed_cli, installed_desktop) = install_binaries(&current_exe, &bin_dir)?;
            let mut summary = vec![format!("cli -> {}", installed_cli.display())];
            if let Some(ref d) = installed_desktop {
                summary.push(format!("desktop -> {}", d.display()));
            }
            if !no_claude {
                let p = install_claude_hooks(&root, &home, &installed_cli)?;
                summary.push(format!("claude hooks -> {}", p.display()));
            }
            if !no_codex {
                match install_codex_notify(&root, &home, &installed_cli)? {
                    Some(p) => summary.push(format!("codex notify -> {}", p.display())),
                    None => summary.push("codex notify -> skipped (.codex not found)".to_string()),
                }
            }
            if !no_skill {
                let paths = install_agent_skills(&root, &installed_cli)?;
                for p in paths {
                    summary.push(format!("skill -> {}", p.display()));
                }
            }
            if !no_autostart {
                if let Some(ref desktop_exe) = installed_desktop {
                    match install_scheduled_task(desktop_exe, DEFAULT_SCHEDULED_TASK_NAME) {
                        Ok(()) => summary.push(format!(
                            "scheduled task -> {} ({})",
                            DEFAULT_SCHEDULED_TASK_NAME,
                            desktop_exe.display()
                        )),
                        Err(e) => {
                            eprintln!("warning: scheduled task registration failed: {}", e);
                            summary.push(format!("scheduled task -> warning ({})", e));
                        }
                    }
                }
            }
            for line in summary {
                println!("ok: {}", line);
            }
        }
        Commands::Uninstall {
            config_root,
            no_autostart,
        } => {
            let root = resolve_config_root(config_root);
            let c = uninstall_claude_hooks(&root)?;
            let x = uninstall_codex_notify(&root, &home)?;
            let s = uninstall_agent_skills(&root)?;
            let t = if no_autostart {
                false
            } else {
                uninstall_scheduled_task(DEFAULT_SCHEDULED_TASK_NAME).unwrap_or(false)
            };
            println!(
                "uninstalled: claude_hooks={}, codex_notify={}, skills_removed={}, task_removed={}",
                c, x, s, t
            );
        }
        Commands::Doctor {
            project,
            config_root,
            harness,
            json: as_json,
        } => {
            let root = resolve_config_root(config_root);
            let proj_abs = project.map(|p| {
                let raw = p.to_string_lossy().to_string();
                if !p.exists() {
                    // Allow passing a registered project ID to `island doctor --project <id>`
                    if let Ok(list) = get_json_fast::<Vec<Project>>(port, "/v1/projects", 400) {
                        if let Some(found) = list.iter().find(|pr| pr.id == raw || pr.name.eq_ignore_ascii_case(&raw)) {
                            return PathBuf::from(&found.path);
                        }
                    } else if let Ok(store) = IslandStore::load(home.clone(), port) {
                        if let Some(found) = store.find_project(&raw) {
                            return PathBuf::from(&found.path);
                        }
                    }
                }
                std::fs::canonicalize(&p).unwrap_or(p)
            });
            let detected_harness = harness.or_else(detect_current_harness);
            let report = run_doctor_with_harness(
                &root,
                &home,
                proj_abs.as_deref(),
                detected_harness.as_deref(),
            );
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for c in &report.checks {
                    let mark = if c.ok { "PASS" } else { "FAIL" };
                    println!("[{}] step {}: {} — {}", mark, c.step, c.name, c.detail);
                }
                if !report.ok {
                    std::process::exit(2);
                }
            }
        }
        Commands::Todo { action } => match action {
            TodoAction::List => {
                if let Ok(list) = get_json_fast::<Vec<TodoItem>>(port, "/v1/todos", 400) {
                    println!("{}", serde_json::to_string_pretty(&list)?);
                } else {
                    let store = IslandStore::load(home, port)?;
                    println!("{}", serde_json::to_string_pretty(store.todos())?);
                }
            }
            TodoAction::Add { text, project } => {
                let payload = json!({ "text": text, "project_id": project });
                if let Ok(resp) = post_json_fast(port, "/v1/todos", &payload, 500) {
                    println!("{}", resp);
                } else {
                    let mut store = IslandStore::load(home, port)?;
                    let item = store.add_todo(&text, project)?;
                    println!("{}", serde_json::to_string_pretty(&item)?);
                }
            }
            TodoAction::Toggle { id } => {
                let url = format!("/v1/todos/{}", id);
                if let Ok(resp) = patch_json_fast(port, &url, &json!({ "toggle": true }), 500) {
                    println!("{}", resp);
                } else {
                    let mut store = IslandStore::load(home, port)?;
                    let ok = store.toggle_todo(&id)?;
                    println!("{}", json!({ "ok": ok, "offline": true }));
                }
            }
            TodoAction::Rm { id } => {
                let url = format!("/v1/todos/{}", id);
                if let Ok(resp) = delete_fast(port, &url, 500) {
                    println!("{}", resp);
                } else {
                    let mut store = IslandStore::load(home, port)?;
                    let ok = store.delete_todo(&id)?;
                    println!("{}", json!({ "ok": ok, "offline": true }));
                }
            }
        },
        Commands::Status { json: as_json } => {
            if let Ok(snap) = get_json_fast::<IslandSnapshot>(port, "/state", 400) {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&snap)?);
                } else {
                    println!("daemon: running on 127.0.0.1:{}", snap.daemon_port);
                    for p in &snap.projects {
                        println!("- {} [{}] ({}) agents={}", p.name, p.note, p.display_path, p.agents.len());
                    }
                    if snap.projects.is_empty() {
                        println!("(no projects registered; run `island register .`)");
                    }
                }
            } else {
                let mut store = IslandStore::load(home, port)?;
                let snap = store.snapshot(Utc::now(), false);
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&snap)?);
                } else {
                    println!("daemon: not running (offline view)");
                    for p in &snap.projects {
                        println!("- {} ({})", p.name, p.display_path);
                    }
                }
            }
        }
        Commands::Replay {
            path,
            harness,
            json: as_json,
        } => {
            let report = island_core::replay::replay_path(&path, harness.as_deref())?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "replayed {} files, {} lines, {} events, {} sessions",
                    report.files_processed,
                    report.lines_processed,
                    report.events_emitted,
                    report.sessions.len()
                );
                for s in &report.sessions {
                    println!(
                        "\n[{}] {} (final={:?}, waits={}, subs={}, title={})",
                        s.harness,
                        s.session_id,
                        s.final_mode,
                        s.wait_count,
                        s.subagent_events,
                        s.title.as_deref().unwrap_or("-")
                    );
                    for pt in &s.timeline {
                        let sub_tag = if pt.parent_session_id.is_some() {
                            " [sub]"
                        } else {
                            ""
                        };
                        println!(
                            "  {} {:?}{} — {}",
                            pt.at.format("%H:%M:%S"),
                            pt.mode,
                            sub_tag,
                            pt.label
                        );
                    }
                }
                for d in &report.drift {
                    if d.unknown_recent > 0 || d.drifted {
                        println!(
                            "drift[{}]: known={} unknown={} drifted={} samples={:?}",
                            d.harness, d.known_recent, d.unknown_recent, d.drifted, d.unknown_samples
                        );
                    }
                }
            }
        }
        Commands::Daemon { port } => {
            tracing_subscriber::fmt::init();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let _running = start_daemon(home, port, dirs::home_dir()).await?;
                tokio::signal::ctrl_c().await?;
                Ok::<(), anyhow::Error>(())
            })?;
        }
    }
    Ok(())
}

fn detect_current_harness() -> Option<String> {
    let env_nonempty = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    if env_nonempty("CLAUDE_CODE_SESSION_ID").is_some()
        || env_nonempty("CLAUDE_SESSION_ID").is_some()
        || env_nonempty("CLAUDE_CODE_ENTRYPOINT").is_some()
    {
        Some("claude".to_string())
    } else if env_nonempty("ANTIGRAVITY_CONVERSATION_ID").is_some()
        || env_nonempty("ANTIGRAVITY_LS_ADDRESS").is_some()
    {
        Some("antigravity".to_string())
    } else if env_nonempty("CODEX_THREAD_ID").is_some()
        || env_nonempty("CODEX_SESSION_ID").is_some()
    {
        Some("codex".to_string())
    } else if env_nonempty("DSH_SESSION_ID").is_some() {
        Some("deepseek".to_string())
    } else {
        None
    }
}

fn resolve_config_root(explicit: Option<PathBuf>) -> PathBuf {
    explicit
        .or_else(|| dirs::home_dir())
        .unwrap_or_else(|| Path::new(".").to_path_buf())
}

fn resolve_project_arg_for_bind(raw: &str) -> String {
    let p = Path::new(raw);
    if raw == "." || raw.contains('\\') || raw.contains('/') || raw.contains(':') || p.exists() {
        if let Ok(abs) = std::fs::canonicalize(p) {
            let s = abs.to_string_lossy().to_string();
            return s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
        }
    }
    raw.to_string()
}

/// Auto-detect current conversation session ID & harness from environment variables,
/// falling back only to a unique recent Codex main thread in this directory.
fn detect_current_session(
    explicit_session: Option<String>,
    explicit_harness: Option<String>,
) -> Result<(String, String)> {
    let env_nonempty = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    let hint = explicit_harness.as_deref().map(|h| h.trim().to_ascii_lowercase());
    let allow = |h: &str| hint.as_deref().is_none_or(|requested| h == requested);
    let mut candidates = [
        ("claude", env_nonempty("CLAUDE_CODE_SESSION_ID").or_else(|| env_nonempty("CLAUDE_SESSION_ID"))),
        ("antigravity", env_nonempty("ANTIGRAVITY_CONVERSATION_ID")),
        ("codex", env_nonempty("CODEX_THREAD_ID").or_else(|| env_nonempty("CODEX_SESSION_ID"))),
        ("deepseek", env_nonempty("DSH_SESSION_ID")),
    ].into_iter().filter_map(|(h, id)| Some((id?, h))).filter(|(_, h)| allow(h));
    let candidate = candidates.next();
    if candidates.next().is_some() {
        anyhow::bail!("检测到多个工具的会话 ID，请用 --harness 指定当前工具");
    }
    let (auto_sid, auto_harness) = if let Some((sid, h)) = candidate {
        (Some(sid), Some(h.to_string()))
    } else if allow("codex") && explicit_session.is_none() {
        let sessions = env_nonempty("CODEX_HOME").map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|p| p.join(".codex")));
        let sid = sessions.and_then(|root| {
            let cwd = std::env::current_dir().ok()?;
            codex::find_latest_rollout_session_for_cwd(&root.join("sessions"), &cwd.to_string_lossy())
        });
        (sid, Some("codex".to_string()))
    } else {
        (None, None)
    };

    let sid = explicit_session
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(auto_sid)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "could not auto-detect session id from env or Codex rollout; run `island sessions` and pass `--session <id>`"
            )
        })?;

    let harness = explicit_harness
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .or(auto_harness)
        .unwrap_or_else(|| "claude".to_string());

    Ok((sid, harness))
}
