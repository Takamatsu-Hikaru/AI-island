use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use toml_edit::{Array, DocumentMut, Item, Value as TomlValue};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const HOOK_MARKER: &str = "--agent-island-hook";
pub const DEFAULT_SCHEDULED_TASK_NAME: &str = "AgentIslandAutoStart";

const CLAUDE_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Notification",
    "Stop",
    "SubagentStart",
    "SubagentStop",
    "SessionEnd",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexNotifyChain {
    pub original_notify: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallReport {
    pub claude_settings_path: Option<PathBuf>,
    pub codex_config_path: Option<PathBuf>,
    pub skill_paths: Vec<PathBuf>,
    pub changed: Vec<String>,
}

/// Fixed per-user installation bin directory: `%LOCALAPPDATA%\AgentIsland\bin`.
pub fn default_install_bin_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let trimmed = local.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("AgentIsland").join("bin");
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("AgentIsland")
        .join("bin")
}

/// Atomically copy `island.exe` (and sibling `agent-island-desktop.exe` if present) into `install_bin_dir`
/// using a temporary filename + atomic replace (`MoveFileExW`). Safe even when updating in place.
pub fn install_binaries(
    source_cli_exe: &Path,
    install_bin_dir: &Path,
) -> Result<(PathBuf, Option<PathBuf>)> {
    fs::create_dir_all(install_bin_dir)
        .with_context(|| format!("create install bin dir {}", install_bin_dir.display()))?;

    let cli_name = source_cli_exe
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "island.exe".to_string());
    let dst_cli = install_bin_dir.join(&cli_name);
    copy_file_atomic(source_cli_exe, &dst_cli)?;

    let mut installed_desktop = None;
    if let Some(src_dir) = source_cli_exe.parent() {
        let src_desktop = src_dir.join("agent-island-desktop.exe");
        if src_desktop.exists() {
            let dst_desktop = install_bin_dir.join("agent-island-desktop.exe");
            copy_file_atomic(&src_desktop, &dst_desktop)?;
            installed_desktop = Some(dst_desktop);
        }
    }
    Ok((dst_cli, installed_desktop))
}

fn copy_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    let src_norm = crate::paths::normalize_path_key(&src.to_string_lossy());
    let dst_norm = crate::paths::normalize_path_key(&dst.to_string_lossy());
    if src_norm == dst_norm && dst.exists() {
        return Ok(());
    }
    let bytes = fs::read(src).with_context(|| format!("read {}", src.display()))?;
    crate::paths::write_file_atomic(dst, &bytes)
        .with_context(|| format!("atomic install {}", dst.display()))?;
    Ok(())
}

/// Resolve a WindowsApps executable path that may contain an older MSIX package version number.
/// Example: `C:\Program Files\WindowsApps\OpenAI.Codex_26.1100.0.0_x64__2p2nqsd0c76g0\app\cua.exe`
/// If that exact version path no longer exists after a Store update, scans the sibling `WindowsApps`
/// directory for the newest matching `<PackageName>_*__<PublisherId>` folder containing the same relative exe.
pub fn resolve_windowsapps_exe(raw_path: &str) -> PathBuf {
    let p = PathBuf::from(raw_path);
    if p.exists() {
        return p;
    }
    if let Some(resolved) = resolve_windowsapps_exe_with_root(raw_path, None) {
        return resolved;
    }
    p
}

pub fn resolve_windowsapps_exe_with_root(
    raw_path: &str,
    override_apps_root: Option<&Path>,
) -> Option<PathBuf> {
    let norm = raw_path.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let marker = "/windowsapps/";
    let idx = lower.find(marker)?;
    let prefix = &norm[..idx + marker.len()];
    let after = &norm[idx + marker.len()..];
    let (pkg_dir, rel_exe) = after.split_once('/')?;

    // Package folder format: `<Name>_<Version>_<Arch>_<ResourceId>_<PublisherId>`
    // Split on `__` to get publisher id, and first `_` to get package name prefix.
    let (before_pub, pub_id) = pkg_dir.rsplit_once("__")?;
    let (pkg_name, _) = before_pub.split_once('_')?;
    let name_prefix = format!("{}_", pkg_name.to_ascii_lowercase());
    let pub_suffix = format!("__{}", pub_id.to_ascii_lowercase());

    let apps_root = override_apps_root
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(prefix));
    let entries = fs::read_dir(&apps_root).ok()?;

    let mut candidates: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        let fl = fname.to_ascii_lowercase();
        if fl.starts_with(&name_prefix) && fl.ends_with(&pub_suffix) {
            let candidate_exe = entry.path().join(rel_exe.replace('/', "\\"));
            if candidate_exe.exists() {
                let ver_part = &fname[pkg_name.len() + 1..];
                let ver_str = ver_part.split('_').next().unwrap_or("");
                let parsed_ver: Vec<u64> = ver_str
                    .split('.')
                    .map(|seg| seg.parse::<u64>().unwrap_or(0))
                    .collect();
                candidates.push((parsed_ver, candidate_exe));
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, p)| p)
}

/// Idempotently install Agent Island hooks into Claude Code's `settings.json`
/// without overwriting any existing user settings or hooks, preserving exact JSON key order (`preserve_order`).
pub fn install_claude_hooks(
    config_root: &Path,
    island_home: &Path,
    island_exe: &Path,
) -> Result<PathBuf> {
    let claude_dir = config_root.join(".claude");
    fs::create_dir_all(&claude_dir)?;
    let settings_path = claude_dir.join("settings.json");

    let mut root: Value = if settings_path.exists() {
        let raw = fs::read_to_string(&settings_path)
            .with_context(|| format!("read {}", settings_path.display()))?;
        backup_once(island_home, "claude-settings.json.bak", &raw)?;
        let stripped = raw.trim_start_matches('\u{FEFF}').trim();
        if stripped.is_empty() {
            json!({})
        } else {
            serde_json::from_str(stripped).with_context(|| {
                format!(
                    "refusing to overwrite invalid JSON in {}",
                    settings_path.display()
                )
            })?
        }
    } else {
        json!({})
    };

    if !root.is_object() {
        root = json!({});
    }
    let root_obj = root.as_object_mut().unwrap();
    let hooks_val = root_obj
        .entry("hooks".to_string())
        .or_insert_with(|| json!({}));
    if !hooks_val.is_object() {
        *hooks_val = json!({});
    }
    let hooks_obj = hooks_val.as_object_mut().unwrap();
    let exe_str = island_exe.to_string_lossy().replace('\\', "/");

    for &event_name in CLAUDE_HOOK_EVENTS {
        let cmd = format!(
            "\"{}\" hook claude {} {}",
            exe_str, event_name, HOOK_MARKER
        );
        let arr_val = hooks_obj
            .entry(event_name.to_string())
            .or_insert_with(|| json!([]));
        if !arr_val.is_array() {
            *arr_val = json!([]);
        }
        let arr = arr_val.as_array_mut().unwrap();

        // Remove any previous agent-island entry so install is strictly idempotent
        arr.retain(|entry| !is_island_claude_entry(entry));

        arr.push(json!({
            "matcher": "",
            "hooks": [
                {
                    "type": "command",
                    "command": cmd,
                    "timeout": 2
                }
            ]
        }));
    }

    write_atomic(&settings_path, &serde_json::to_string_pretty(&root)?)?;
    Ok(settings_path)
}

/// Cleanly remove ONLY Agent Island's hook entries from Claude Code's `settings.json`,
/// leaving all other user hooks, settings, and exact key ordering untouched.
pub fn uninstall_claude_hooks(config_root: &Path) -> Result<bool> {
    let settings_path = config_root.join(".claude").join("settings.json");
    if !settings_path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(&settings_path)?;
    let stripped = raw.trim_start_matches('\u{FEFF}').trim();
    if stripped.is_empty() {
        return Ok(false);
    }
    let mut root: Value = serde_json::from_str(stripped).with_context(|| {
        format!(
            "refusing to modify invalid JSON in {}",
            settings_path.display()
        )
    })?;
    let mut removed_any = false;

    if let Some(hooks_obj) = root.get_mut("hooks").and_then(Value::as_object_mut) {
        let keys: Vec<String> = hooks_obj.keys().cloned().collect();
        for k in keys {
            if let Some(arr) = hooks_obj.get_mut(&k).and_then(Value::as_array_mut) {
                let before = arr.len();
                arr.retain(|entry| !is_island_claude_entry(entry));
                if arr.len() != before {
                    removed_any = true;
                }
                if arr.is_empty() {
                    hooks_obj.shift_remove(&k);
                }
            }
        }
        if hooks_obj.is_empty() {
            if let Some(obj) = root.as_object_mut() {
                obj.shift_remove("hooks");
            }
        }
    }

    if removed_any {
        write_atomic(&settings_path, &serde_json::to_string_pretty(&root)?)?;
    }
    Ok(removed_any)
}

fn desktop_notify(args: &[String]) -> bool {
    args.first()
        .and_then(|exe| exe.rsplit(['/', '\\']).next())
        .is_some_and(|exe| exe.eq_ignore_ascii_case("codex-computer-use.exe") || exe.eq_ignore_ascii_case("cua.exe"))
        && args.get(1).is_some_and(|a| a == "turn-ended")
}

fn nested_island(args: &[String]) -> Option<(usize, Vec<String>)> {
    if !desktop_notify(args) { return None; }
    let index = args.iter().position(|arg| arg == "--previous-notify")? + 1;
    let inner = serde_json::from_str::<Vec<String>>(args.get(index)?).ok()?;
    let valid = inner.get(1).is_some_and(|a| a == "hook")
        && inner.get(2).is_some_and(|a| a == "codex")
        && inner.iter().any(|a| a == HOOK_MARKER);
    valid.then_some((index, inner))
}

fn set_notify(doc: &mut DocumentMut, args: Vec<String>) {
    let mut arr = Array::new();
    for arg in args { arr.push(arg); }
    doc["notify"] = Item::Value(TomlValue::Array(arr));
}

/// Idempotently install Agent Island into Codex `config.toml`'s `notify` array.
/// If Codex is NOT installed (`~/.codex/config.toml` does not exist), skips cleanly and returns `Ok(None)`
/// without creating `~/.codex/config.toml`!
pub fn install_codex_notify(
    config_root: &Path,
    island_home: &Path,
    island_exe: &Path,
) -> Result<Option<PathBuf>> {
    let config_path = config_root.join(".codex").join("config.toml");
    if !config_path.exists() {
        return Ok(None);
    }

    let raw = if config_path.exists() {
        let s = fs::read_to_string(&config_path)
            .with_context(|| format!("read {}", config_path.display()))?;
        backup_once(island_home, "codex-config.toml.bak", &s)?;
        s.trim_start_matches('\u{FEFF}').to_string()
    } else {
        String::new()
    };

    let mut doc = raw
        .parse::<DocumentMut>()
        .with_context(|| format!("parse TOML {}", config_path.display()))?;

    let chain_path = island_home.join("codex-notify-chain.json");

    let existing_notify = extract_toml_string_array(doc.get("notify"));
    if let Some(mut wrapper) = existing_notify.clone() {
        if let Some((index, mut inner)) = nested_island(&wrapper) {
            if Path::new(&inner[0]) != island_exe {
                inner[0] = island_exe.to_string_lossy().into_owned();
                wrapper[index] = serde_json::to_string(&inner)?;
                set_notify(&mut doc, wrapper);
                write_atomic(&config_path, &doc.to_string())?;
            }
            return Ok(Some(config_path));
        }
    }
    let already_ours = existing_notify
        .as_ref()
        .map(|arr| arr.iter().any(|s| s == HOOK_MARKER))
        .unwrap_or(false);

    if !already_ours {
        fs::create_dir_all(island_home)?;
        let chain = CodexNotifyChain {
            original_notify: existing_notify,
        };
        write_atomic(&chain_path, &serde_json::to_string_pretty(&chain)?)?;
    }

    let mut arr = Array::new();
    arr.push(island_exe.to_string_lossy().to_string());
    arr.push("hook".to_string());
    arr.push("codex".to_string());
    arr.push(HOOK_MARKER.to_string());
    doc["notify"] = Item::Value(TomlValue::Array(arr));

    write_atomic(&config_path, &doc.to_string())?;
    Ok(Some(config_path))
}

/// Restore Codex `config.toml`'s original `notify` entry (or remove it if none existed before).
pub fn uninstall_codex_notify(config_root: &Path, island_home: &Path) -> Result<bool> {
    let config_path = config_root.join(".codex").join("config.toml");
    if !config_path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(&config_path)?;
    let mut doc = raw.trim_start_matches('\u{FEFF}').parse::<DocumentMut>()?;

    let existing = extract_toml_string_array(doc.get("notify"));
    if let Some(mut wrapper) = existing.clone() {
        if let Some((index, _)) = nested_island(&wrapper) {
            let chain_path = island_home.join("codex-notify-chain.json");
            let previous = fs::read_to_string(&chain_path).ok()
                .and_then(|raw| serde_json::from_str::<CodexNotifyChain>(&raw).ok())
                .and_then(|c| c.original_notify)
                .filter(|args| !args.is_empty() && !desktop_notify(args));
            if let Some(args) = previous {
                wrapper[index] = serde_json::to_string(&args)?;
            } else {
                wrapper.drain(index-1..=index);
            }
            set_notify(&mut doc, wrapper);
            write_atomic(&config_path, &doc.to_string())?;
            let _ = fs::remove_file(chain_path);
            return Ok(true);
        }
    }
    let is_ours = existing
        .as_ref()
        .map(|arr| arr.iter().any(|s| s == HOOK_MARKER))
        .unwrap_or(false);
    if !is_ours {
        return Ok(false);
    }

    let chain_path = island_home.join("codex-notify-chain.json");
    let chain: Option<CodexNotifyChain> = fs::read_to_string(&chain_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    match chain.and_then(|c| c.original_notify) {
        Some(orig) if !orig.is_empty() => {
            let mut arr = Array::new();
            for s in orig {
                arr.push(s);
            }
            doc["notify"] = Item::Value(TomlValue::Array(arr));
        }
        _ => {
            doc.remove("notify");
        }
    }

    write_atomic(&config_path, &doc.to_string())?;
    let _ = fs::remove_file(&chain_path);
    Ok(true)
}

pub fn load_codex_notify_chain(island_home: &Path) -> Option<Vec<String>> {
    let chain_path = island_home.join("codex-notify-chain.json");
    let raw = fs::read_to_string(&chain_path).ok()?;
    let chain: CodexNotifyChain = serde_json::from_str(&raw).ok()?;
    let args = chain.original_notify.filter(|v| !v.is_empty())?;
    // After a Desktop upgrade the old desktop handler may already be our caller.
    if desktop_notify(&args) {
        // Pair the chain with its own installation, including isolated homes.
        let cfg = island_home.parent()?.join(".codex/config.toml");
        if let Ok(raw) = fs::read_to_string(cfg) {
            if let Ok(doc) = raw.trim_start_matches('\u{FEFF}').parse::<DocumentMut>() {
                if extract_toml_string_array(doc.get("notify")).and_then(|v| nested_island(&v)).is_some() {
                    return None;
                }
            }
        }
    }
    Some(args)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Determine the current Windows `DOMAIN\USERNAME` (or `COMPUTERNAME\USERNAME`) so Task Scheduler
/// creates a per-user `LogonTrigger` task without requiring administrator privileges.
pub fn current_windows_user_id() -> Option<String> {
    let user = std::env::var("USERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let domain = std::env::var("USERDOMAIN")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(match domain {
        Some(d) => format!("{}\\{}", d, user),
        None => user,
    })
}

/// Decode raw console output bytes from Windows tools like `schtasks.exe` (which emit in the
/// system OEM/ANSI code page such as GBK CP936 on zh-CN Windows instead of UTF-8).
pub fn decode_windows_console_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn MultiByteToWideChar(
                code_page: u32,
                dw_flags: u32,
                lp_multi_byte_str: *const u8,
                cb_multi_byte: i32,
                lp_wide_char_str: *mut u16,
                cch_wide_char: i32,
            ) -> i32;
        }
        const CP_OEMCP: u32 = 1;
        const CP_ACP: u32 = 0;
        for cp in [CP_OEMCP, CP_ACP, 936] {
            unsafe {
                let needed = MultiByteToWideChar(
                    cp,
                    0,
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    std::ptr::null_mut(),
                    0,
                );
                if needed > 0 {
                    let mut wide = vec![0u16; needed as usize];
                    let written = MultiByteToWideChar(
                        cp,
                        0,
                        bytes.as_ptr(),
                        bytes.len() as i32,
                        wide.as_mut_ptr(),
                        needed,
                    );
                    if written > 0 {
                        return String::from_utf16_lossy(&wide[..written as usize]);
                    }
                }
            }
        }
    }
    String::from_utf8_lossy(bytes).to_string()
}

/// Generate Windows Task Scheduler XML for logon auto-start (5s delay so login stays fast)
/// with automatic crash restart (1-minute interval, up to 3 attempts), scoped to the current user.
pub fn generate_scheduled_task_xml(desktop_exe: &Path) -> String {
    generate_scheduled_task_xml_for_user(desktop_exe, current_windows_user_id().as_deref())
}

pub fn generate_scheduled_task_xml_for_user(
    desktop_exe: &Path,
    user_id: Option<&str>,
) -> String {
    let exe_escaped = xml_escape(&desktop_exe.to_string_lossy());
    let work_dir = desktop_exe
        .parent()
        .map(|p| xml_escape(&p.to_string_lossy()))
        .unwrap_or_default();
    let user_xml_trigger = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|u| format!("\n      <UserId>{}</UserId>", xml_escape(u)))
        .unwrap_or_default();
    let user_xml_principal = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|u| format!("      <UserId>{}</UserId>\n", xml_escape(u)))
        .unwrap_or_default();

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Agent Island desktop attention manager (auto-start with crash restart)</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <Delay>PT5S</Delay>{user_trigger}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
{user_principal}      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe}</Command>
      <WorkingDirectory>{wd}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        user_trigger = user_xml_trigger,
        user_principal = user_xml_principal,
        exe = exe_escaped,
        wd = work_dir
    )
}

#[cfg(windows)]
pub fn install_scheduled_task(desktop_exe: &Path, task_name: &str) -> Result<()> {
    let xml = generate_scheduled_task_xml(desktop_exe);
    // Task Scheduler XML expects UTF-16LE with BOM when declared encoding="UTF-16"
    let mut bytes = Vec::with_capacity(2 + xml.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let tmp_xml = std::env::temp_dir().join(format!(
        "agent-island-task-{}.xml",
        uuid::Uuid::new_v4().simple()
    ));
    fs::write(&tmp_xml, &bytes)?;

    let out = Command::new("schtasks.exe")
        .args([
            "/Create",
            "/TN",
            task_name,
            "/XML",
            &tmp_xml.to_string_lossy(),
            "/F",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let _ = fs::remove_file(&tmp_xml);

    let out = out.context("run schtasks.exe /Create")?;
    if !out.status.success() {
        let stderr = decode_windows_console_bytes(&out.stderr);
        let stdout = decode_windows_console_bytes(&out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        anyhow::bail!("schtasks /Create failed: {}", detail);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn install_scheduled_task(_desktop_exe: &Path, _task_name: &str) -> Result<()> {
    Ok(())
}

#[cfg(windows)]
pub fn uninstall_scheduled_task(task_name: &str) -> Result<bool> {
    let out = Command::new("schtasks.exe")
        .args(["/Delete", "/TN", task_name, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("run schtasks.exe /Delete")?;
    Ok(out.status.success())
}

#[cfg(not(windows))]
pub fn uninstall_scheduled_task(_task_name: &str) -> Result<bool> {
    Ok(false)
}

/// Install the "接入灵动岛" agent skill into all verified user-level skill locations:
/// - Claude Code: `~/.claude/skills/agent-island/SKILL.md`
/// - Codex: `~/.codex/skills/agent-island/SKILL.md`
/// - Antigravity / cross-agent: `~/.agents/skills/agent-island/SKILL.md` and `~/.gemini/config/skills/agent-island/SKILL.md`
pub fn install_agent_skills(config_root: &Path, island_exe: &Path) -> Result<Vec<PathBuf>> {
    let exe_str = island_exe.to_string_lossy().replace('\\', "/");
    let skill_md = include_str!("../../../skills/connect-agent-island/SKILL.md")
        .replace("%LOCALAPPDATA%/AgentIsland/bin/island.exe", &exe_str);

    let mut written = Vec::new();
    for rel in [
        ".claude/skills/agent-island/SKILL.md",
        ".codex/skills/agent-island/SKILL.md",
        ".agents/skills/agent-island/SKILL.md",
        ".gemini/config/skills/agent-island/SKILL.md",
    ] {
        let dst = config_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        write_atomic(&dst, &skill_md)?;
        written.push(dst);
    }
    Ok(written)
}

pub fn uninstall_agent_skills(config_root: &Path) -> Result<usize> {
    let mut count = 0;
    for rel in [
        ".claude/skills/agent-island",
        ".codex/skills/agent-island",
        ".agents/skills/agent-island",
        ".gemini/config/skills/agent-island",
    ] {
        let dir = config_root.join(rel);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
            count += 1;
        }
    }
    Ok(count)
}

pub fn has_claude_hooks(config_root: &Path) -> bool {
    extract_claude_hook_exe(config_root).is_some()
}

/// Extract the `island.exe` path configured inside `~/.claude/settings.json` Agent Island hook entries.
pub fn extract_claude_hook_exe(config_root: &Path) -> Option<PathBuf> {
    let p = config_root.join(".claude").join("settings.json");
    let raw = fs::read_to_string(&p).ok()?;
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{FEFF}')).ok()?;
    let hooks_obj = val.get("hooks")?.as_object()?;
    for arr_val in hooks_obj.values() {
        let Some(arr) = arr_val.as_array() else {
            continue;
        };
        for entry in arr {
            let Some(inner) = entry.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            for h in inner {
                let Some(cmd) = h.get("command").and_then(Value::as_str) else {
                    continue;
                };
                if cmd.contains(HOOK_MARKER) {
                    let trimmed = cmd.trim();
                    let exe = if let Some(rest) = trimmed.strip_prefix('"') {
                        rest.split('"').next().unwrap_or("")
                    } else {
                        trimmed.split_whitespace().next().unwrap_or("")
                    };
                    if !exe.is_empty() {
                        return Some(PathBuf::from(exe));
                    }
                }
            }
        }
    }
    None
}

pub fn has_codex_notify(config_root: &Path) -> bool {
    extract_codex_notify_exe(config_root).is_some()
}

/// Extract the `island.exe` path configured inside `~/.codex/config.toml`'s `notify` array.
pub fn extract_codex_notify_exe(config_root: &Path) -> Option<PathBuf> {
    let p = config_root.join(".codex").join("config.toml");
    let raw = fs::read_to_string(&p).ok()?;
    let doc = raw.trim_start_matches('\u{FEFF}').parse::<DocumentMut>().ok()?;
    let arr = extract_toml_string_array(doc.get("notify"))?;
    if let Some((_, inner)) = nested_island(&arr) {
        let outer = PathBuf::from(&arr[0]);
        if !outer.is_file() { return Some(outer); }
        return inner.first().filter(|s| !s.is_empty()).map(PathBuf::from);
    }
    if arr.iter().any(|s| s == HOOK_MARKER) {
        arr.first().filter(|s| !s.is_empty()).map(PathBuf::from)
    } else {
        None
    }
}

fn is_island_claude_entry(entry: &Value) -> bool {
    entry.to_string().contains(HOOK_MARKER)
}

fn extract_toml_string_array(item: Option<&Item>) -> Option<Vec<String>> {
    let arr = item?.as_value()?.as_array()?;
    let mut out = Vec::new();
    for v in arr.iter() {
        if let Some(s) = v.as_str() {
            out.push(s.to_string());
        }
    }
    Some(out)
}

fn backup_once(island_home: &Path, name: &str, content: &str) -> Result<()> {
    let backup_dir = island_home.join("backups");
    fs::create_dir_all(&backup_dir)?;
    let dst = backup_dir.join(name);
    if !dst.exists() {
        fs::write(&dst, content)?;
    }
    Ok(())
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    crate::paths::write_file_atomic(path, content.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn claude_install_is_idempotent_and_preserves_key_order() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("island-home");
        let claude_dir = dir.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings = claude_dir.join("settings.json");
        // Deliberately non-alphabetical key order: zebra -> alpha -> middle -> hooks
        fs::write(
            &settings,
            r#"{"zebra":1,"alpha":"opus","middle":true,"hooks":{"Stop":[{"matcher":"","hooks":[{"type":"command","command":"echo user-hook"}]}]}}"#,
        )
        .unwrap();

        let exe = PathBuf::from(r"C:\bin\island.exe");
        install_claude_hooks(dir.path(), &home, &exe).unwrap();
        install_claude_hooks(dir.path(), &home, &exe).unwrap(); // second run idempotent

        let raw_after_install = fs::read_to_string(&settings).unwrap();
        let v: Value = serde_json::from_str(&raw_after_install).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["zebra", "alpha", "middle", "hooks"]);
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);

        assert!(uninstall_claude_hooks(dir.path()).unwrap());
        let raw_after_uninstall = fs::read_to_string(&settings).unwrap();
        let after: Value = serde_json::from_str(&raw_after_uninstall).unwrap();
        let keys_after: Vec<&String> = after.as_object().unwrap().keys().collect();
        assert_eq!(keys_after, vec!["zebra", "alpha", "middle", "hooks"]);
        assert_eq!(after["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(after["hooks"]["Stop"][0].to_string().contains("user-hook"));
        assert!(!after.to_string().contains(HOOK_MARKER));
    }

    #[test]
    fn codex_install_skips_when_not_installed_and_chains_when_present() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("island-home");
        let exe = PathBuf::from(r"C:\bin\island.exe");

        // No .codex dir -> MUST skip cleanly and NOT create .codex/config.toml!
        assert!(install_codex_notify(dir.path(), &home, &exe).unwrap().is_none());
        assert!(!dir.path().join(".codex").exists());

        // Now create .codex/config.toml -> chains existing notify and restores cleanly
        let codex_dir = dir.path().join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let cfg = codex_dir.join("config.toml");
        fs::write(
            &cfg,
            "model = \"gpt-6.2-astra\"\nnotify = [ \"C:\\\\existing\\\\cua.exe\", \"turn-ended\" ]\n",
        )
        .unwrap();

        assert!(install_codex_notify(dir.path(), &home, &exe).unwrap().is_some());
        assert!(install_codex_notify(dir.path(), &home, &exe).unwrap().is_some()); // idempotent

        assert!(has_codex_notify(dir.path()));
        let chained = load_codex_notify_chain(&home).unwrap();
        assert_eq!(chained, vec![r"C:\existing\cua.exe", "turn-ended"]);

        assert!(uninstall_codex_notify(dir.path(), &home).unwrap());
        assert!(!has_codex_notify(dir.path()));
        let restored = fs::read_to_string(&cfg).unwrap();
        assert!(restored.contains("cua.exe"));
        assert!(restored.contains("gpt-6.2-astra"));
    }

    #[test]
    fn claude_install_handles_utf8_bom_and_refuses_corrupt_json() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("island-home");
        let claude_dir = dir.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings = claude_dir.join("settings.json");

        fs::write(&settings, "\u{FEFF}{\"model\":\"opus\",\"keepMe\":123}").unwrap();
        let exe = PathBuf::from(r"C:\bin\island.exe");
        install_claude_hooks(dir.path(), &home, &exe).unwrap();
        let after = fs::read_to_string(&settings).unwrap();
        assert!(after.contains("keepMe"));
        assert!(after.contains(HOOK_MARKER));

        let broken = "{ not valid json";
        fs::write(&settings, broken).unwrap();
        assert!(install_claude_hooks(dir.path(), &home, &exe).is_err());
        assert_eq!(fs::read_to_string(&settings).unwrap(), broken);
    }

    #[test]
    fn windowsapps_resolver_upgrades_stale_version_path() {
        let dir = tempdir().unwrap();
        let apps = dir.path().join("WindowsApps");
        let newer = apps
            .join("OpenAI.Codex_26.1205.100.0_x64__2p2nqsd0c76g0")
            .join("app")
            .join("cua.exe");
        let older = apps
            .join("OpenAI.Codex_26.1120.6357.0_x64__2p2nqsd0c76g0")
            .join("app")
            .join("cua.exe");
        fs::create_dir_all(newer.parent().unwrap()).unwrap();
        fs::create_dir_all(older.parent().unwrap()).unwrap();
        fs::write(&newer, b"new").unwrap();
        fs::write(&older, b"old").unwrap();

        let stale = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1000.0.0_x64__2p2nqsd0c76g0\app\cua.exe";
        let resolved = resolve_windowsapps_exe_with_root(stale, Some(&apps)).unwrap();
        assert_eq!(resolved, newer);
    }
}
