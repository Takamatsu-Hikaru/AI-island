use chrono::Utc;
use island_core::model::*;
use island_core::win_jump::{plan_jump_action, JumpAction};

fn make_session(id: &str, harness: &str, terminal: TerminalTarget) -> AgentSession {
    AgentSession {
        id: id.to_string(),
        project_id: "demo".to_string(),
        harness: harness.to_string(),
        mode: AgentMode::Wait,
        short: "等你".to_string(),
        label: "等你确认".to_string(),
        title: None,
        title_priority: 0,
        last_message: None,
        cwd: terminal.cwd.clone(),
        traj: Vec::new(),
        subs: Vec::new(),
        terminal,
        started_at: Utc::now(),
        updated_at: Utc::now(),
        leaving: false,
        gone: false,
        source: "hook".to_string(),
        last_hook_at: None,
        remote_host: None,
    }
}

#[test]
fn vscode_claude_plans_focus_and_session_uri() {
    let sess = make_session(
        "11111111-1111-4111-8111-111111111111",
        "claude",
        TerminalTarget {
            kind: TerminalKind::VsCode,
            hwnd: Some(0x1234),
            entrypoint: Some("claude-vscode".to_string()),
            cwd: Some(r"C:\workspace\demo".to_string()),
            ..Default::default()
        },
    );
    let action = plan_jump_action(Some(&sess), "demo", r"C:\workspace\demo", true, true);
    assert_eq!(
        action,
        JumpAction::VsCodeClaudeUri {
            hwnd: Some(0x1234),
            uri: "vscode://anthropic.claude-code/open?session=11111111-1111-4111-8111-111111111111"
                .to_string(),
        }
    );
}

#[test]
fn terminal_claude_focuses_live_window_or_resumes_in_new_wt_tab_when_exited() {
    let sess = make_session(
        "22222222-2222-4222-8222-222222222222",
        "claude",
        TerminalTarget {
            kind: TerminalKind::WindowsTerminal,
            hwnd: Some(0x5678),
            pid: Some(4242),
            cwd: Some(r"C:\workspace\demo".to_string()),
            ..Default::default()
        },
    );

    // Live window -> focus HWND directly
    let live = plan_jump_action(Some(&sess), "demo", r"C:\workspace\demo", true, true);
    assert_eq!(
        live,
        JumpAction::FocusHwnd {
            hwnd: 0x5678,
            label: "Windows Terminal".to_string(),
        }
    );

    // Process exited / window gone -> resume in new Windows Terminal tab
    let dead = plan_jump_action(Some(&sess), "demo", r"C:\workspace\demo", false, false);
    assert_eq!(
        dead,
        JumpAction::ResumeInNewTerminal {
            harness: "claude".to_string(),
            session_id: "22222222-2222-4222-8222-222222222222".to_string(),
            cwd: r"C:\workspace\demo".to_string(),
            command: vec![
                "claude".to_string(),
                "--resume".to_string(),
                "22222222-2222-4222-8222-222222222222".to_string(),
            ],
        }
    );
}

#[test]
fn terminal_codex_resumes_with_codex_resume_when_exited() {
    let sess = make_session(
        "01a20000-0000-7000-8000-000000000001",
        "codex",
        TerminalTarget {
            kind: TerminalKind::WindowsTerminal,
            hwnd: None,
            pid: None,
            cwd: Some(r"C:\workspace\demo".to_string()),
            ..Default::default()
        },
    );
    let action = plan_jump_action(Some(&sess), "demo", r"C:\workspace\demo", false, false);
    assert_eq!(
        action,
        JumpAction::ResumeInNewTerminal {
            harness: "codex".to_string(),
            session_id: "01a20000-0000-7000-8000-000000000001".to_string(),
            cwd: r"C:\workspace\demo".to_string(),
            command: vec![
                "codex".to_string(),
                "resume".to_string(),
                "01a20000-0000-7000-8000-000000000001".to_string(),
            ],
        }
    );
}

#[test]
fn codex_desktop_uses_codex_threads_uri_and_antigravity_focuses_by_exe() {
    let codex_desk = make_session(
        "01a20000-0000-7000-8000-000000000009",
        "codex",
        TerminalTarget {
            kind: TerminalKind::CodexDesktop,
            cwd: Some(r"C:\workspace\demo".to_string()),
            ..Default::default()
        },
    );
    let act1 = plan_jump_action(Some(&codex_desk), "demo", r"C:\workspace\demo", false, true);
    assert_eq!(
        act1,
        JumpAction::CodexDesktopUri {
            uri: "codex://threads/01a20000-0000-7000-8000-000000000009".to_string(),
        }
    );

    let agy = make_session(
        "cc41204b-e52e-4838-8d57-358be8ef8701",
        "antigravity",
        TerminalTarget {
            kind: TerminalKind::Antigravity,
            cwd: Some(r"C:\workspace\demo".to_string()),
            ..Default::default()
        },
    );
    let act2 = plan_jump_action(Some(&agy), "demo", r"C:\workspace\demo", false, true);
    assert_eq!(
        act2,
        JumpAction::FocusAppByExe {
            exe_names: vec!["antigravity.exe".to_string()],
            label: "Antigravity".to_string(),
        }
    );
}
