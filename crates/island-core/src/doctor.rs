use crate::http_client::{get_json_fast, post_json_fast_with_home, read_daemon_port};
use crate::installer::{extract_claude_hook_exe, extract_codex_notify_exe};
use crate::model::{known_harness_color, JoinBanner, JoinPhase};
use crate::server::DOCTOR_PROBE_SESSION_ID;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub step: u8,
    pub name: String,
    pub ok: bool,
    pub config_path: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub checks: Vec<DoctorCheck>,
    pub failed_step: Option<u8>,
    pub failed_reason: Option<String>,
    pub failed_config_path: Option<String>,
}

/// Run the full multi-step `island doctor` verification.
/// Never mutates user configs; verifies daemon health, installed hook exe existence,
/// optional Codex setup (skipped cleanly if Codex isn't installed), real hook execution roundtrip,
/// and adapter format drift.
pub fn run_doctor(config_root: &Path, island_home: &Path, project_path: Option<&Path>) -> DoctorReport {
    run_doctor_with_harness(config_root, island_home, project_path, None)
}

pub fn run_doctor_with_harness(
    config_root: &Path,
    island_home: &Path,
    project_path: Option<&Path>,
    registering_harness: Option<&str>,
) -> DoctorReport {
    let mut checks = Vec::new();
    let port = read_daemon_port(island_home);

    // Step 1: Daemon health check
    let health_ok = get_json_fast::<Value>(port, "/health", 350).is_ok();
    checks.push(DoctorCheck {
        step: 1,
        name: "daemon".to_string(),
        ok: health_ok,
        config_path: Some(island_home.join("daemon.port").to_string_lossy().to_string()),
        detail: if health_ok {
            format!("灵动岛服务在 127.0.0.1:{} 正常响应", port)
        } else {
            format!("灵动岛服务未在 127.0.0.1:{} 运行", port)
        },
    });

    // Step 2: Claude Code hook config + verify configured exe ACTUALLY exists!
    let claude_path = config_root.join(".claude").join("settings.json");
    let claude_exe = extract_claude_hook_exe(config_root);
    let (claude_ok, claude_detail) = match &claude_exe {
        Some(exe) if exe.exists() => (
            true,
            format!("Claude Code hooks 已配置（{}）", exe.display()),
        ),
        Some(exe) => (
            false,
            format!("Claude hook 指向的程序不存在：{}", exe.display()),
        ),
        None => (false, "Claude Code 的 hooks 没写进配置".to_string()),
    };
    checks.push(DoctorCheck {
        step: 2,
        name: "claude_hooks".to_string(),
        ok: claude_ok,
        config_path: Some(claude_path.to_string_lossy().to_string()),
        detail: claude_detail,
    });

    // Step 3: Codex notify config — skip cleanly if Codex isn't installed (NEVER fail or create config.toml!)
    let codex_path = config_root.join(".codex").join("config.toml");
    let codex_exe = extract_codex_notify_exe(config_root);
    if !codex_path.exists() {
        checks.push(DoctorCheck {
            step: 3,
            name: "codex_notify".to_string(),
            ok: true,
            config_path: None,
            detail: "未安装 Codex，已跳过".to_string(),
        });
    } else {
        let (codex_ok, codex_detail) = match &codex_exe {
            Some(exe) if exe.exists() => (
                true,
                "Codex notify 已配置（保留原有链路）".to_string(),
            ),
            Some(exe) => (
                false,
                format!("Codex notify 指向的程序不存在：{}", exe.display()),
            ),
            None => (false, "codex 的 notify 没写进配置".to_string()),
        };
        checks.push(DoctorCheck {
            step: 3,
            name: "codex_notify".to_string(),
            ok: codex_ok,
            config_path: Some(codex_path.to_string_lossy().to_string()),
            detail: codex_detail,
        });
    }

    // Step 4: Project directory exists (if specified)
    if let Some(proj) = project_path {
        let exists = proj.exists();
        checks.push(DoctorCheck {
            step: 4,
            name: "project_path".to_string(),
            ok: exists,
            config_path: Some(proj.to_string_lossy().to_string()),
            detail: if exists {
                "项目路径存在".to_string()
            } else {
                "项目路径不存在".to_string()
            },
        });
    }

    // Step 5: Real hook roundtrip! Actually execute the installed `island.exe hook claude SessionStart`
    // and verify the running daemon received the probe event and matched the registered project!
    if health_ok {
        if let Some(proj) = project_path {
            let installed_exe = claude_exe
                .filter(|p| p.exists())
                .or_else(|| codex_exe.filter(|p| p.exists()));

            let (roundtrip_ok, roundtrip_detail, cfg_path) = match installed_exe {
                Some(exe) => {
                    let started_at = Utc::now();
                    match run_real_hook_probe(&exe, island_home, port, proj, started_at) {
                        Ok(true) => (
                            true,
                            "已实测运行 hook，事件成功到达灵动岛并匹配项目".to_string(),
                            Some(exe.to_string_lossy().to_string()),
                        ),
                        Ok(false) => (
                            false,
                            "hook 已执行，但灵动岛未匹配到登记项目（检查项目是否已登记）".to_string(),
                            Some(exe.to_string_lossy().to_string()),
                        ),
                        Err(e) => (
                            false,
                            format!("实测运行 hook 失败：{}", e),
                            Some(exe.to_string_lossy().to_string()),
                        ),
                    }
                }
                None => (
                    false,
                    "找不到已安装的 island.exe，无法实测 hook".to_string(),
                    Some(claude_path.to_string_lossy().to_string()),
                ),
            };

            checks.push(DoctorCheck {
                step: 5,
                name: "event_roundtrip".to_string(),
                ok: roundtrip_ok,
                config_path: cfg_path,
                detail: roundtrip_detail,
            });
        }
    }

    // Step 6: Format drift check
    let drifted: Vec<String> = crate::adapters::drift_report()
        .into_iter()
        .filter(|d| d.drifted)
        .map(|d| format!("{} ({})", d.harness, d.unknown_samples.join(", ")))
        .collect();
    if !drifted.is_empty() {
        checks.push(DoctorCheck {
            step: 6,
            name: "format_drift".to_string(),
            ok: false,
            config_path: None,
            detail: format!("检测到未知事件格式漂移：{}", drifted.join("; ")),
        });
    }

    let first_fail = checks.iter().find(|c| !c.ok).cloned();
    let ok = first_fail.is_none();

    let report = DoctorReport {
        ok,
        failed_step: first_fail.as_ref().map(|c| c.step),
        failed_reason: first_fail.as_ref().map(|c| c.detail.clone()),
        failed_config_path: first_fail.as_ref().and_then(|c| c.config_path.clone()),
        checks,
    };

    // Notify daemon of doctor failure (or clear prior failure on pass) using authenticated token
    if health_ok {
        if let (Some(proj), Some(fail)) = (project_path, first_fail.as_ref()) {
            let name = proj
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "project".to_string());
            let creature = registering_harness
                .and_then(known_harness_color)
                .unwrap_or("#E8906B")
                .to_string();
            let banner = JoinBanner {
                project_id: name.to_ascii_lowercase(),
                name,
                desc: String::new(),
                color: "#FFB340".to_string(),
                creature,
                phase: JoinPhase::Failed,
                reason: Some(fail.detail.clone()),
                project_path: Some(proj.to_string_lossy().to_string()),
                config_path: fail.config_path.clone(),
                doctor_step: Some(fail.step),
                updated_at: Utc::now(),
            };
            let _ = post_json_fast_with_home(island_home, port, "/v1/join", &Some(banner), 300);
        } else if ok {
            let _ = post_json_fast_with_home(
                island_home,
                port,
                "/v1/join",
                &Option::<JoinBanner>::None,
                300,
            );
        }
    }

    report
}

fn run_real_hook_probe(
    exe: &Path,
    island_home: &Path,
    port: u16,
    project_path: &Path,
    started_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let payload = serde_json::json!({
        "session_id": DOCTOR_PROBE_SESSION_ID,
        "hook_event_name": "SessionStart",
        "cwd": project_path.to_string_lossy().to_string()
    })
    .to_string();

    let mut cmd = Command::new(exe);
    cmd.args(["hook", "claude", "SessionStart", "--agent-island-hook"])
        .env("AGENT_ISLAND_HOME", island_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.as_bytes());
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        anyhow::bail!("hook exit code {:?}", output.status.code());
    }

    // Confirm daemon received our probe event at or after `started_at`
    let status: Value = get_json_fast(port, "/v1/doctor/probe-status", 400)
        .map_err(|e| anyhow::anyhow!("probe-status query failed: {}", e))?;
    if status.get("received").and_then(Value::as_bool) != Some(true) {
        anyhow::bail!("daemon did not receive hook probe event");
    }
    if let Some(ts_str) = status.get("received_at").and_then(Value::as_str) {
        if let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) {
            if ts.with_timezone(&Utc) < started_at - chrono::Duration::seconds(2) {
                anyhow::bail!("daemon probe timestamp is stale");
            }
        }
    }
    Ok(status
        .get("matched_project_id")
        .and_then(Value::as_str)
        .is_some())
}
