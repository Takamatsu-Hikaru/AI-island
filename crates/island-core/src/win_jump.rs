use crate::model::{AgentSession, JumpResult, TerminalKind, TerminalTarget};
use std::env;
use std::path::Path;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Pure, unit-testable plan describing how "前往" should open a specific conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JumpAction {
    /// Focus VS Code window (by HWND or code.exe) and open `vscode://anthropic.claude-code/open?session=<id>`.
    VsCodeClaudeUri { hwnd: Option<isize>, uri: String },
    /// Focus an already-running terminal/host window directly by its recorded HWND.
    FocusHwnd { hwnd: isize, label: String },
    /// Focus an already-running terminal/host window by its ancestor/agent PID.
    FocusPid { pid: u32, label: String },
    /// Launch a new Windows Terminal tab resuming the exited Claude / Codex CLI conversation in its original cwd.
    ResumeInNewTerminal {
        harness: String,
        session_id: String,
        cwd: String,
        command: Vec<String>,
    },
    /// Focus Codex Desktop (`chatgpt.exe`/`codex.exe`) and open `codex://threads/<id>`.
    CodexDesktopUri { uri: String },
    /// Focus a dedicated desktop app strictly by executable filename (never arbitrary window title substrings!).
    FocusAppByExe {
        exe_names: Vec<String>,
        label: String,
    },
    /// Fallback: open a new terminal in the project directory when no session or resume command is available.
    OpenProjectDir { cwd: String },
}

fn is_valid_session_id_for_uri(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && !trimmed.ends_with("-default")
        && !trimmed.ends_with("-session")
        && !trimmed.ends_with("-cli")
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Decide the exact host-specific jump action without performing OS side effects (unit-testable).
pub fn plan_jump_action(
    session: Option<&AgentSession>,
    _project_name: &str,
    project_path: &str,
    hwnd_is_live: bool,
    pid_is_alive: bool,
) -> JumpAction {
    let Some(sess) = session else {
        return JumpAction::OpenProjectDir {
            cwd: project_path.to_string(),
        };
    };

    let harness = sess.harness.to_ascii_lowercase();
    let t = &sess.terminal;
    let cwd = t
        .cwd
        .clone()
        .or_else(|| sess.cwd.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| project_path.to_string());
    let has_valid_sid = is_valid_session_id_for_uri(&sess.id);

    // 1. VS Code Claude (`CLAUDE_CODE_ENTRYPOINT=claude-vscode` or TerminalKind::VsCode)
    let is_vscode_claude = harness == "claude"
        && (t
            .entrypoint
            .as_deref()
            .map(|e| e.eq_ignore_ascii_case("claude-vscode"))
            .unwrap_or(false)
            || t.kind == TerminalKind::VsCode);
    if is_vscode_claude && has_valid_sid {
        return JumpAction::VsCodeClaudeUri {
            hwnd: if hwnd_is_live { t.hwnd } else { None },
            uri: format!("vscode://anthropic.claude-code/open?session={}", sess.id),
        };
    }

    // 2. Codex Desktop app -> `codex://threads/<id>`
    if harness == "codex" && t.kind == TerminalKind::CodexDesktop {
        if has_valid_sid {
            return JumpAction::CodexDesktopUri {
                uri: format!("codex://threads/{}", sess.id),
            };
        }
        return JumpAction::FocusAppByExe {
            exe_names: vec!["chatgpt.exe".to_string(), "codex.exe".to_string()],
            label: "Codex".to_string(),
        };
    }

    // 3. Antigravity -> bring antigravity.exe window to foreground (no conversation deep-link exists)
    if harness == "antigravity" || t.kind == TerminalKind::Antigravity {
        return JumpAction::FocusAppByExe {
            exe_names: vec!["antigravity.exe".to_string()],
            label: "Antigravity".to_string(),
        };
    }

    // 4. Dedicated multiplexers / ADE hosts (strictly by exe name, NEVER title substring)
    if t.kind == TerminalKind::Herdr {
        return JumpAction::FocusAppByExe {
            exe_names: vec!["herdr.exe".to_string()],
            label: "herdr".to_string(),
        };
    }
    if t.kind == TerminalKind::Orca {
        return JumpAction::FocusAppByExe {
            exe_names: vec!["orca.exe".to_string()],
            label: "Orca".to_string(),
        };
    }

    // 5. Terminal sessions (Windows Terminal / ConHost / WSL / VS Code integrated terminal):
    //    If original window is still live -> bring it to foreground directly.
    if hwnd_is_live {
        if let Some(hwnd) = t.hwnd {
            return JumpAction::FocusHwnd {
                hwnd,
                label: t.kind.display_label().to_string(),
            };
        }
    }
    if pid_is_alive {
        if let Some(pid) = t.pid {
            return JumpAction::FocusPid {
                pid,
                label: t.kind.display_label().to_string(),
            };
        }
    }

    // 6. Terminal Claude / Codex CLI whose process has exited -> resume in a new Windows Terminal tab!
    if harness == "claude" && has_valid_sid {
        return JumpAction::ResumeInNewTerminal {
            harness: "claude".to_string(),
            session_id: sess.id.clone(),
            cwd,
            command: vec![
                "claude".to_string(),
                "--resume".to_string(),
                sess.id.clone(),
            ],
        };
    }
    if harness == "codex" && has_valid_sid {
        return JumpAction::ResumeInNewTerminal {
            harness: "codex".to_string(),
            session_id: sess.id.clone(),
            cwd,
            command: vec![
                "codex".to_string(),
                "resume".to_string(),
                sess.id.clone(),
            ],
        };
    }

    // 7. VS Code without a Claude session ID
    if t.kind == TerminalKind::VsCode {
        return JumpAction::FocusAppByExe {
            exe_names: vec!["code.exe".to_string()],
            label: "VS Code".to_string(),
        };
    }

    JumpAction::OpenProjectDir { cwd }
}

/// Ultra-fast (<0.1ms) terminal metadata capture using environment variables only (no Win32 EnumWindows).
/// Ideal for high-frequency tool hooks (`PreToolUse` / `PostToolUse`) where `SessionStart` / `UserPromptSubmit`
/// already recorded the session's window HWND.
pub fn capture_current_terminal_env_only() -> TerminalTarget {
    let cwd = env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    let wt_session = env::var("WT_SESSION").ok().filter(|s| !s.is_empty());
    let term_program = env::var("TERM_PROGRAM").ok().unwrap_or_default();
    let vscode_ipc = env::var("VSCODE_IPC_HOOK_CLI").ok().filter(|s| !s.is_empty());
    let entrypoint = env::var("CLAUDE_CODE_ENTRYPOINT").ok().filter(|s| !s.is_empty());
    let codex_desktop = env::var("CODEX_WORK_DESKTOP").ok().filter(|s| !s.is_empty());
    let wsl_distro = env::var("WSL_DISTRO_NAME").ok().filter(|s| !s.is_empty());
    let herdr_pane = env::var("HERDR_PANE_ID").ok().filter(|s| !s.is_empty());
    let orca_session = env::var("ORCA_SESSION_ID").ok().filter(|s| !s.is_empty());
    let pid = env::var("CLAUDE_PID")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&p| p > 0);

    let kind = if herdr_pane.is_some() {
        TerminalKind::Herdr
    } else if orca_session.is_some() {
        TerminalKind::Orca
    } else if codex_desktop.is_some() {
        TerminalKind::CodexDesktop
    } else if entrypoint
        .as_deref()
        .map(|e| e.eq_ignore_ascii_case("claude-vscode"))
        .unwrap_or(false)
        || vscode_ipc.is_some()
        || term_program.eq_ignore_ascii_case("vscode")
    {
        TerminalKind::VsCode
    } else if wt_session.is_some() {
        TerminalKind::WindowsTerminal
    } else if wsl_distro.is_some() {
        TerminalKind::Wsl
    } else {
        TerminalKind::Unknown
    };

    TerminalTarget {
        kind,
        hwnd: None,
        pid,
        wt_session,
        tab_title: None,
        pane_id: herdr_pane.or(orca_session),
        entrypoint,
        cwd,
        resume_cmd: None,
    }
}

/// Capture current terminal/window context at hook invocation time.
/// Designed to finish in <5ms so hooks stay well under the 50ms budget.
pub fn capture_current_terminal() -> TerminalTarget {
    let cwd = env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    let wt_session = env::var("WT_SESSION").ok().filter(|s| !s.is_empty());
    let term_program = env::var("TERM_PROGRAM").ok().unwrap_or_default();
    let vscode_ipc = env::var("VSCODE_IPC_HOOK_CLI").ok().filter(|s| !s.is_empty());
    let entrypoint = env::var("CLAUDE_CODE_ENTRYPOINT").ok().filter(|s| !s.is_empty());
    let codex_desktop = env::var("CODEX_WORK_DESKTOP").ok().filter(|s| !s.is_empty());
    let wsl_distro = env::var("WSL_DISTRO_NAME").ok().filter(|s| !s.is_empty());
    let herdr_pane = env::var("HERDR_PANE_ID").ok().filter(|s| !s.is_empty());
    let orca_session = env::var("ORCA_SESSION_ID").ok().filter(|s| !s.is_empty());

    let (pid, hwnd, tab_title, host_exe) = capture_ancestor_window();

    let kind = if herdr_pane.is_some() {
        TerminalKind::Herdr
    } else if orca_session.is_some() {
        TerminalKind::Orca
    } else if codex_desktop.is_some()
        || matches!(host_exe.as_deref(), Some("chatgpt.exe"))
    {
        TerminalKind::CodexDesktop
    } else if entrypoint
        .as_deref()
        .map(|e| e.eq_ignore_ascii_case("claude-vscode"))
        .unwrap_or(false)
        || vscode_ipc.is_some()
        || term_program.eq_ignore_ascii_case("vscode")
        || matches!(host_exe.as_deref(), Some("code.exe"))
    {
        TerminalKind::VsCode
    } else if wt_session.is_some() || matches!(host_exe.as_deref(), Some("windowsterminal.exe")) {
        TerminalKind::WindowsTerminal
    } else if matches!(host_exe.as_deref(), Some("antigravity.exe")) {
        TerminalKind::Antigravity
    } else if wsl_distro.is_some() {
        TerminalKind::Wsl
    } else {
        TerminalKind::ConHost
    };

    TerminalTarget {
        kind,
        hwnd,
        pid,
        wt_session,
        tab_title,
        pane_id: herdr_pane.or(orca_session),
        entrypoint,
        cwd,
        resume_cmd: None,
    }
}

#[cfg(windows)]
pub fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
pub fn is_pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(windows)]
fn is_hwnd_live(raw_hwnd: isize) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible};
    let hwnd = raw_hwnd as HWND;
    unsafe { !hwnd.is_null() && IsWindow(hwnd) != 0 && IsWindowVisible(hwnd) != 0 }
}

#[cfg(not(windows))]
fn is_hwnd_live(_raw_hwnd: isize) -> bool {
    false
}

#[cfg(windows)]
fn build_process_map() -> std::collections::HashMap<u32, (u32, String)> {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    let mut proc_map: HashMap<u32, (u32, String)> = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap != INVALID_HANDLE_VALUE && !snap.is_null() {
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let nul_pos = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe = String::from_utf16_lossy(&entry.szExeFile[..nul_pos])
                        .to_ascii_lowercase();
                    proc_map.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
        }
    }
    proc_map
}

#[cfg(windows)]
fn get_parent_pid_fast(pid: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    #[repr(C)]
    struct ProcessBasicInformation {
        exit_status: isize,
        peb_base_address: usize,
        affinity_mask: usize,
        base_priority: isize,
        unique_process_id: usize,
        inherited_from_unique_process_id: usize,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process_handle: HANDLE,
            process_information_class: u32,
            process_information: *mut core::ffi::c_void,
            process_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut pbi: ProcessBasicInformation = std::mem::zeroed();
        let mut ret_len: u32 = 0;
        let status = NtQueryInformationProcess(
            handle,
            0, // ProcessBasicInformation
            &mut pbi as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<ProcessBasicInformation>() as u32,
            &mut ret_len,
        );
        CloseHandle(handle);
        if status == 0 && pbi.inherited_from_unique_process_id > 0 {
            Some(pbi.inherited_from_unique_process_id as u32)
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn get_exe_basename_fast(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let base = full.rsplit(['\\', '/']).next().unwrap_or(&full);
        Some(base.to_ascii_lowercase())
    }
}

#[cfg(windows)]
fn capture_ancestor_window() -> (Option<u32>, Option<isize>, Option<String>, Option<String>) {
    use std::collections::{HashMap, HashSet};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    let my_pid = std::process::id();

    // Direct O(depth) ancestor walk via NtQueryInformationProcess (<0.2ms, avoids CreateToolhelp32Snapshot!)
    let mut chain: Vec<(u32, String)> = Vec::with_capacity(10);
    let mut exe_by_pid: HashMap<u32, String> = HashMap::with_capacity(10);
    let mut cur = my_pid;
    for _ in 0..10 {
        let Some(ppid) = get_parent_pid_fast(cur) else {
            break;
        };
        if ppid == 0 || ppid == cur || exe_by_pid.contains_key(&ppid) {
            break;
        }
        let pexe = get_exe_basename_fast(ppid).unwrap_or_default();
        exe_by_pid.insert(ppid, pexe.clone());
        chain.push((ppid, pexe));
        cur = ppid;
    }

    // Skip ephemeral shell wrappers spawned to run the hook command!
    let is_ephemeral_shell = |exe: &str| {
        matches!(
            exe,
            "cmd.exe" | "sh.exe" | "bash.exe" | "pwsh.exe" | "powershell.exe" | "conhost.exe"
        )
    };
    let agent_pid = chain
        .iter()
        .find(|(_, exe)| !is_ephemeral_shell(exe))
        .map(|(pid, _)| *pid);

    let known_host_exe = chain
        .iter()
        .find(|(_, exe)| is_known_terminal_exe(exe))
        .map(|(_, exe)| exe.clone());

    // Single EnumWindows pass matching against all ancestor PIDs
    let ancestor_set: HashSet<u32> = chain.iter().map(|(pid, _)| *pid).collect();
    if let Some((hwnd, title, pid)) = find_visible_window_for_pids(&ancestor_set) {
        let exe = exe_by_pid.get(&pid).cloned().or(known_host_exe);
        return (agent_pid, Some(hwnd as isize), Some(title), exe);
    }

    // Only accept foreground window if it is a known terminal/editor/harness host (never Chrome/Slack!)
    unsafe {
        let fg: HWND = GetForegroundWindow();
        if !fg.is_null() {
            let mut fg_pid: u32 = 0;
            GetWindowThreadProcessId(fg, &mut fg_pid);
            let fg_exe = exe_by_pid
                .get(&fg_pid)
                .cloned()
                .or_else(|| get_exe_basename_fast(fg_pid))
                .unwrap_or_default();
            if is_known_terminal_exe(&fg_exe) {
                let title = get_window_title(fg);
                return (
                    agent_pid,
                    Some(fg as isize),
                    Some(title),
                    Some(fg_exe),
                );
            }
        }
    }

    (agent_pid, None, None, known_host_exe)
}

#[cfg(windows)]
fn is_known_terminal_exe(exe: &str) -> bool {
    matches!(
        exe,
        "windowsterminal.exe"
            | "code.exe"
            | "cursor.exe"
            | "chatgpt.exe"
            | "herdr.exe"
            | "orca.exe"
            | "antigravity.exe"
            | "wezterm-gui.exe"
            | "alacritty.exe"
            | "mintty.exe"
            | "hyper.exe"
            | "tabby.exe"
    )
}

#[cfg(not(windows))]
fn capture_ancestor_window() -> (Option<u32>, Option<isize>, Option<String>, Option<String>) {
    (Some(std::process::id()), None, None, None)
}

#[cfg(windows)]
fn find_visible_window_for_pids(
    target_pids: &std::collections::HashSet<u32>,
) -> Option<(windows_sys::Win32::Foundation::HWND, String, u32)> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Search<'a> {
        pids: &'a std::collections::HashSet<u32>,
        found: Option<(HWND, String, u32)>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Search<'_>);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if ctx.pids.contains(&pid) {
            let title = get_window_title(hwnd);
            if !title.trim().is_empty() {
                ctx.found = Some((hwnd, title, pid));
                return 0;
            }
        }
        1
    }

    let mut search = Search {
        pids: target_pids,
        found: None,
    };
    unsafe {
        EnumWindows(Some(enum_cb), &mut search as *mut Search<'_> as LPARAM);
    }
    search.found
}

#[cfg(windows)]
fn find_visible_window_for_pid(
    target_pid: u32,
) -> Option<(windows_sys::Win32::Foundation::HWND, String)> {
    let mut set = std::collections::HashSet::with_capacity(1);
    set.insert(target_pid);
    find_visible_window_for_pids(&set).map(|(h, t, _)| (h, t))
}

/// Strictly find a visible top-level window owned by one of the exact executable filenames (e.g. `code.exe`, `antigravity.exe`).
/// Never matches arbitrary window title substrings (prevents jumping to Chrome or unrelated apps!).
#[cfg(windows)]
fn find_visible_window_by_exe_names(
    exe_names: &[String],
) -> Option<(windows_sys::Win32::Foundation::HWND, String)> {
    use std::collections::HashSet;
    let proc_map = build_process_map();
    let targets: HashSet<String> = exe_names.iter().map(|s| s.to_ascii_lowercase()).collect();
    let pids: HashSet<u32> = proc_map
        .iter()
        .filter(|(_, (_, exe))| targets.contains(exe))
        .map(|(pid, _)| *pid)
        .collect();
    if pids.is_empty() {
        return None;
    }
    find_visible_window_for_pids(&pids).map(|(h, t, _)| (h, t))
}

#[cfg(windows)]
fn get_window_title(hwnd: windows_sys::Win32::Foundation::HWND) -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowTextLengthW, GetWindowTextW};
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }
}

#[cfg(windows)]
fn focus_hwnd(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<[i32; 4]> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
        IsWindow, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    unsafe {
        if IsWindow(hwnd) == 0 {
            return None;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }

        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.is_null() {
            GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let target_tid = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());

        if fg_tid != 0 && fg_tid != cur_tid {
            AttachThreadInput(cur_tid, fg_tid, 1);
        }
        if target_tid != 0 && target_tid != cur_tid {
            AttachThreadInput(cur_tid, target_tid, 1);
        }

        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);

        if fg_tid != 0 && fg_tid != cur_tid {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
        if target_tid != 0 && target_tid != cur_tid {
            AttachThreadInput(cur_tid, target_tid, 0);
        }

        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) != 0 {
            Some([rect.left, rect.top, rect.right, rect.bottom])
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn open_uri(uri: &str) -> bool {
    Command::new("cmd.exe")
        .args(["/C", "start", "", uri])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .is_ok()
}

#[cfg(not(windows))]
fn open_uri(_uri: &str) -> bool {
    false
}

/// Jump directly to the conversation for `session` (VS Code Claude URI, live terminal HWND,
/// WT `--resume` / `resume`, Codex Desktop `codex://threads/<id>`, or dedicated app by exe name).
/// Never uses arbitrary window title substring matching.
pub fn jump_to_session(
    session: Option<&AgentSession>,
    project_name: &str,
    project_path: &str,
) -> JumpResult {
    let hwnd_live = session
        .and_then(|s| s.terminal.hwnd)
        .map(is_hwnd_live)
        .unwrap_or(false);
    let pid_alive = session
        .and_then(|s| s.terminal.pid)
        .map(is_pid_alive)
        .unwrap_or(false);

    let action = plan_jump_action(session, project_name, project_path, hwnd_live, pid_alive);
    execute_jump_action(action, project_name)
}

fn execute_jump_action(action: JumpAction, project_name: &str) -> JumpResult {
    match action {
        JumpAction::VsCodeClaudeUri { hwnd, uri } => {
            #[cfg(windows)]
            let rect = {
                use windows_sys::Win32::Foundation::HWND;
                if let Some(h) = hwnd {
                    focus_hwnd(h as HWND)
                } else {
                    find_visible_window_by_exe_names(&["code.exe".to_string()])
                        .and_then(|(h, _)| focus_hwnd(h))
                }
            };
            #[cfg(not(windows))]
            let rect: Option<[i32; 4]> = None;

            let opened = open_uri(&uri);
            JumpResult {
                ok: opened || rect.is_some(),
                used_fallback: false,
                target_label: "VS Code".to_string(),
                message: if opened {
                    "VS Code · 已定位对话".to_string()
                } else {
                    "VS Code".to_string()
                },
                target_rect: rect,
            }
        }
        JumpAction::FocusHwnd { hwnd, label } => {
            #[cfg(windows)]
            {
                use windows_sys::Win32::Foundation::HWND;
                if let Some(rect) = focus_hwnd(hwnd as HWND) {
                    return JumpResult {
                        ok: true,
                        used_fallback: false,
                        target_label: label.clone(),
                        message: label,
                        target_rect: Some(rect),
                    };
                }
            }
            JumpResult {
                ok: false,
                used_fallback: true,
                target_label: label,
                message: "原窗口已关闭".to_string(),
                target_rect: None,
            }
        }
        JumpAction::FocusPid { pid, label } => {
            #[cfg(windows)]
            {
                if let Some((hwnd, _)) = find_visible_window_for_pid(pid) {
                    if let Some(rect) = focus_hwnd(hwnd) {
                        return JumpResult {
                            ok: true,
                            used_fallback: false,
                            target_label: label.clone(),
                            message: label,
                            target_rect: Some(rect),
                        };
                    }
                }
            }
            JumpResult {
                ok: false,
                used_fallback: true,
                target_label: label,
                message: "原进程窗口不可见".to_string(),
                target_rect: None,
            }
        }
        JumpAction::ResumeInNewTerminal {
            harness,
            cwd,
            command,
            ..
        } => {
            let launched = launch_wt_resume(&cwd, &command);
            if launched {
                JumpResult {
                    ok: true,
                    used_fallback: true,
                    target_label: format!("Windows Terminal ({})", harness),
                    message: "已在新窗口恢复".to_string(),
                    target_rect: None,
                }
            } else {
                JumpResult {
                    ok: false,
                    used_fallback: true,
                    target_label: project_name.to_string(),
                    message: "原窗口已关闭且无法启动新终端".to_string(),
                    target_rect: None,
                }
            }
        }
        JumpAction::CodexDesktopUri { uri } => {
            #[cfg(windows)]
            let rect = find_visible_window_by_exe_names(&[
                "chatgpt.exe".to_string(),
                "codex.exe".to_string(),
            ])
            .and_then(|(h, _)| focus_hwnd(h));
            #[cfg(not(windows))]
            let rect: Option<[i32; 4]> = None;

            let opened = open_uri(&uri);
            JumpResult {
                ok: opened || rect.is_some(),
                used_fallback: false,
                target_label: "Codex".to_string(),
                message: if opened {
                    "Codex · 已定位对话".to_string()
                } else {
                    "Codex".to_string()
                },
                target_rect: rect,
            }
        }
        JumpAction::FocusAppByExe { exe_names, label } => {
            #[cfg(windows)]
            {
                if let Some((hwnd, _)) = find_visible_window_by_exe_names(&exe_names) {
                    if let Some(rect) = focus_hwnd(hwnd) {
                        return JumpResult {
                            ok: true,
                            used_fallback: false,
                            target_label: label.clone(),
                            message: label,
                            target_rect: Some(rect),
                        };
                    }
                }
            }
            JumpResult {
                ok: false,
                used_fallback: true,
                target_label: label.clone(),
                message: format!("未找到运行中的 {} 窗口", label),
                target_rect: None,
            }
        }
        JumpAction::OpenProjectDir { cwd } => {
            let dir = Path::new(&cwd);
            let launched = if dir.exists() {
                let wt_ok = Command::new("wt.exe")
                    .args(["-w", "0", "nt", "-d", &cwd])
                    .spawn()
                    .is_ok();
                if wt_ok {
                    true
                } else {
                    Command::new("cmd.exe")
                        .args(["/C", "start", "", "/D", &cwd, "powershell.exe"])
                        .spawn()
                        .is_ok()
                }
            } else {
                false
            };

            if launched {
                JumpResult {
                    ok: true,
                    used_fallback: true,
                    target_label: "Windows Terminal".to_string(),
                    message: "已在新窗口打开目录".to_string(),
                    target_rect: None,
                }
            } else {
                JumpResult {
                    ok: false,
                    used_fallback: true,
                    target_label: project_name.to_string(),
                    message: "原窗口已关闭且项目目录不可达".to_string(),
                    target_rect: None,
                }
            }
        }
    }
}

fn launch_wt_resume(cwd: &str, command: &[String]) -> bool {
    let dir_exists = Path::new(cwd).exists();
    let mut args: Vec<String> = vec!["-w".into(), "0".into(), "nt".into()];
    if dir_exists {
        args.push("-d".into());
        args.push(cwd.to_string());
    }
    args.extend(command.iter().cloned());

    if Command::new("wt.exe").args(&args).spawn().is_ok() {
        return true;
    }

    // Fallback to powershell window if Windows Terminal is not installed
    let ps_cmd = command.join(" ");
    let mut c = Command::new("cmd.exe");
    c.args(["/C", "start", ""]);
    if dir_exists {
        c.args(["/D", cwd]);
    }
    c.args(["powershell.exe", "-NoExit", "-Command", &ps_cmd]);
    c.spawn().is_ok()
}

/// Backwards-compatible wrapper when only a TerminalTarget is available.
pub fn jump_to_target(
    target: Option<&TerminalTarget>,
    project_name: &str,
    project_path: &str,
) -> JumpResult {
    let synthetic = target.map(|t| AgentSession {
        id: String::new(),
        project_id: String::new(),
        harness: String::new(),
        mode: crate::model::AgentMode::Think,
        short: String::new(),
        label: String::new(),
        title: None,
        title_priority: 0,
        last_message: None,
        cwd: t.cwd.clone(),
        traj: Vec::new(),
        subs: Vec::new(),
        terminal: t.clone(),
        started_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        leaving: false,
        gone: false,
        source: String::new(),
        last_hook_at: None,
        remote_host: None,
    });
    jump_to_session(synthetic.as_ref(), project_name, project_path)
}
