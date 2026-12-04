use crate::adapters::{clean_display_text, clip_text, parse_epoch_ms_or_now};
use crate::model::{
    AgentMode, AttentionEvent, TerminalKind, TerminalTarget, TITLE_PRIORITY_SESSION_TITLE,
};
use chrono::Utc;
use serde_json::Value;

/// Parse **herdr** v0.9.5 protocol v22 payloads into one or more AttentionEvents.
/// Supports:
/// - `herdr api snapshot` (`{ result: { type: "session_snapshot", snapshot: { agents: [...], panes: [...] } } }`)
/// - `herdr agent list` (`{ result: { type: "agent_list", agents: [...] } }`)
/// - Single `AgentInfo` / `PaneInfo` object (`agent_status: "idle"|"working"|"blocked"|"done"|"unknown"`)
/// - Legacy flat hook JSON (`{ pane_id, cwd, agent, status, summary }`)
pub fn parse_herdr_events(raw_json: &str) -> Vec<AttentionEvent> {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };

    // 1. Real `herdr api snapshot` envelope
    if let Some(agents) = val
        .pointer("/result/snapshot/agents")
        .and_then(Value::as_array)
    {
        return agents.iter().filter_map(parse_herdr_agent_obj).collect();
    }

    // 2. Real `herdr agent list` envelope
    if let Some(agents) = val.pointer("/result/agents").and_then(Value::as_array) {
        return agents.iter().filter_map(parse_herdr_agent_obj).collect();
    }

    // 3. Real herdr subscription event (`{ event: { pane: {...} } }`)
    if let Some(pane) = val.pointer("/event/pane") {
        return parse_herdr_agent_obj(pane).into_iter().collect();
    }

    // 4. Single AgentInfo / PaneInfo / flat payload
    parse_herdr_agent_obj(&val).into_iter().collect()
}

pub fn parse_herdr_event(raw_json: &str) -> Option<AttentionEvent> {
    parse_herdr_events(raw_json).into_iter().next()
}

fn parse_herdr_agent_obj(val: &Value) -> Option<AttentionEvent> {
    let pane_id = val
        .get("pane_id")
        .or_else(|| val.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("herdr-pane")
        .to_string();
    let cwd = val
        .get("foreground_cwd")
        .or_else(|| val.get("cwd"))
        .or_else(|| val.get("working_dir"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let inner_harness = val
        .get("agent")
        .or_else(|| val.get("display_agent"))
        .or_else(|| val.get("harness"))
        .and_then(Value::as_str)
        .unwrap_or("herdr")
        .to_string();
    let status = val
        .get("agent_status")
        .or_else(|| val.get("status"))
        .or_else(|| val.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mode = match status.to_ascii_lowercase().as_str() {
        "blocked" | "waiting" | "stuck" | "needs_attention" | "permission" => AgentMode::Wait,
        "working" | "running" | "active" => AgentMode::Hop,
        "thinking" => AgentMode::Think,
        "done" | "idle" | "completed" => AgentMode::Sleep,
        "exited" | "dead" => AgentMode::Disconnected,
        "unknown" => AgentMode::Uncertain,
        _ => return None,
    };

    let title_opt = val
        .get("name")
        .or_else(|| val.get("terminal_title_stripped"))
        .or_else(|| val.get("title"))
        .and_then(Value::as_str)
        .map(|s| clean_display_text(s, 32))
        .filter(|s| !s.is_empty());

    let msg = val
        .get("summary")
        .or_else(|| val.get("label"))
        .or_else(|| val.get("last_line"))
        .or_else(|| val.get("name"))
        .or_else(|| val.get("title"))
        .and_then(Value::as_str)
        .map(|s| clip_text(s, 28))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("herdr · {}", inner_harness));

    Some(AttentionEvent {
        session_id: format!("herdr-{}", pane_id),
        project_id: None,
        cwd: cwd.clone(),
        harness: inner_harness,
        mode,
        short: Some(clip_text(&msg, 11)),
        label: Some(msg.clone()),
        traj_text: Some(msg),
        parent_session_id: None,
        subagent_done: false,
        terminal: Some(TerminalTarget {
            kind: TerminalKind::Herdr,
            pane_id: Some(pane_id),
            tab_title: title_opt.clone(),
            cwd,
            ..Default::default()
        }),
        source: Some("herdr".to_string()),
        remote_host: val.get("host").and_then(Value::as_str).map(ToString::to_string),
        title_hint: title_opt,
        title_priority: TITLE_PRIORITY_SESSION_TITLE,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    })
}

/// Parse **Orca** v1.4.x (`stablyai/orca`) payloads into one or more AttentionEvents.
/// Supports:
/// - `orca agent list --json` (`AgentListResult`: `{ agents: AgentConversationRow[], truncated }`)
/// - Single `AgentConversationRow` (`{ orcaSessionId, agent, state, workspace, worktreeId, paneKey, title, lastAssistantMessage, updatedAt }`)
/// - Legacy flat hook JSON (`{ worktree_id, repo_path, agent, status, summary }`)
pub fn parse_orca_events(raw_json: &str) -> Vec<AttentionEvent> {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return Vec::new();
    };
    if let Some(agents) = val.get("agents").and_then(Value::as_array) {
        return agents.iter().filter_map(parse_orca_row).collect();
    }
    parse_orca_row(&val).into_iter().collect()
}

pub fn parse_orca_event(raw_json: &str) -> Option<AttentionEvent> {
    parse_orca_events(raw_json).into_iter().next()
}

fn parse_orca_row(val: &Value) -> Option<AttentionEvent> {
    let session_id = val
        .get("orcaSessionId")
        .or_else(|| val.get("session_id"))
        .or_else(|| val.get("worktreeId"))
        .or_else(|| val.get("worktree_id"))
        .or_else(|| val.get("paneKey"))
        .or_else(|| val.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("orca-session")
        .to_string();
    let cwd = val
        .get("workspace")
        .or_else(|| val.get("repo_path"))
        .or_else(|| val.get("worktree_path"))
        .or_else(|| val.get("cwd"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let inner_harness = val
        .get("agent")
        .or_else(|| val.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or("orca")
        .to_string();
    let status = val
        .get("state")
        .or_else(|| val.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mode = match status.to_ascii_lowercase().as_str() {
        "waiting" | "blocked" | "awaiting_input" | "needs_approval" | "attention" => AgentMode::Wait,
        "working" | "running" | "busy" => AgentMode::Hop,
        "thinking" => AgentMode::Think,
        "done" | "completed" | "idle" | "unread" => AgentMode::Sleep,
        "error" | "stopped" => AgentMode::Disconnected,
        _ => return None,
    };

    let title_opt = val
        .get("title")
        .and_then(Value::as_str)
        .map(|s| clean_display_text(s, 36))
        .filter(|s| !s.is_empty());

    let last_msg = val
        .get("lastAssistantMessage")
        .and_then(Value::as_str)
        .map(|s| clean_display_text(s, 160))
        .filter(|s| !s.is_empty());

    let msg = val
        .get("summary")
        .or_else(|| val.get("lastAssistantMessage"))
        .or_else(|| val.get("title"))
        .or_else(|| val.get("branch"))
        .and_then(Value::as_str)
        .map(|s| clip_text(s, 28))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Orca · {}", inner_harness));

    let ts = if let Some(ms) = val.get("updatedAt").and_then(Value::as_i64) {
        parse_epoch_ms_or_now(Some(ms))
    } else {
        Utc::now()
    };

    Some(AttentionEvent {
        session_id: format!("orca-{}", session_id),
        project_id: None,
        cwd: cwd.clone(),
        harness: inner_harness,
        mode,
        short: Some(clip_text(&msg, 11)),
        label: Some(msg.clone()),
        traj_text: Some(msg),
        parent_session_id: None,
        subagent_done: false,
        terminal: Some(TerminalTarget {
            kind: TerminalKind::Orca,
            pane_id: val
                .get("paneKey")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or(Some(session_id)),
            tab_title: title_opt.clone(),
            cwd,
            ..Default::default()
        }),
        source: Some("orca".to_string()),
        remote_host: val
            .get("hostId")
            .or_else(|| val.get("ssh_host"))
            .and_then(Value::as_str)
            .map(ToString::to_string),
        title_hint: title_opt,
        title_priority: TITLE_PRIORITY_SESSION_TITLE,
        last_message: last_msg,
        metadata_only: false,
        is_executor: false,
        timestamp: ts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_herdr_pane_waiting_and_protocol_v22_snapshot() {
        let raw = r#"{"pane_id":"p-42","cwd":"D:\\Billing-App","agent":"claude","status":"stuck","summary":"等待确认执行 git reset"}"#;
        let ev = parse_herdr_event(raw).unwrap();
        assert_eq!(ev.mode, AgentMode::Wait);
        assert_eq!(ev.harness, "claude");
        assert_eq!(ev.terminal.unwrap().kind, TerminalKind::Herdr);

        let snap = r#"{"id":"cli:api:snapshot","result":{"snapshot":{"agents":[{"agent":"claude","agent_status":"blocked","cwd":"D:\\Studio","name":"w1","pane_id":"w1:p1"},{"agent":"codex","agent_status":"working","cwd":"D:\\Studio","name":"w2","pane_id":"w1:p2"}]},"type":"session_snapshot"}}"#;
        let list = parse_herdr_events(snap);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].mode, AgentMode::Wait);
        assert_eq!(list[1].mode, AgentMode::Hop);
    }

    #[test]
    fn parses_orca_worktree_done_and_agent_list() {
        let raw = r#"{"worktree_id":"wt-9","repo_path":"D:\\Studio","agent":"opencode","status":"completed","title":"feat/audio-fix"}"#;
        let ev = parse_orca_event(raw).unwrap();
        assert_eq!(ev.mode, AgentMode::Sleep);
        assert_eq!(ev.harness, "opencode");
        assert_eq!(ev.terminal.unwrap().kind, TerminalKind::Orca);

        let list_raw = r#"{"agents":[{"orcaSessionId":"os-1","kind":"chat","agent":"claude","state":"waiting","worktreeId":"wt-1","workspace":"D:\\Studio","paneKey":"p-1","title":"Fix auth","lastAssistantMessage":"Proceed?","updatedAt":1796262827000}],"truncated":false}"#;
        let evs = parse_orca_events(list_raw);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].mode, AgentMode::Wait);
        assert_eq!(evs[0].title_hint.as_deref(), Some("Fix auth"));
        assert_eq!(evs[0].last_message.as_deref(), Some("Proceed?"));
    }
}
