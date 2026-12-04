use crate::adapters::{
    clean_display_text, clip_text, parse_rfc3339_or_now, record_known_event, record_unknown_event,
};
use crate::model::{
    AgentMode, AttentionEvent, TerminalKind, TerminalTarget, TITLE_PRIORITY_FIRST_PROMPT,
    TITLE_PRIORITY_SESSION_TITLE,
};
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct AntigravityConvMeta {
    pub workspace_cwd: Option<String>,
    pub parent_conversation_id: Option<String>,
    pub root_conversation_id: Option<String>,
    pub title: Option<String>,
    pub ls_pid: Option<u32>,
}

#[derive(Debug, Clone)]
struct HubInfo {
    pid: u32,
    http_port: u16,
    csrf_token: String,
}

/// Find a live Antigravity language server daemon descriptor from `~/.gemini/antigravity/daemon/hub_*.json`.
fn find_live_hub(user_home: &Path) -> Option<HubInfo> {
    let daemon_dir = user_home.join(".gemini").join("antigravity").join("daemon");
    let entries = fs::read_dir(&daemon_dir).ok()?;
    let mut hubs: Vec<(std::time::SystemTime, HubInfo)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !name.starts_with("hub_") || !name.ends_with(".json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let pid = v.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
        let http_port = v.get("httpPort").and_then(Value::as_u64).unwrap_or(0) as u16;
        let csrf = v
            .get("csrfToken")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if pid > 0 && http_port > 0 && !csrf.is_empty() && crate::win_jump::is_pid_alive(pid) {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            hubs.push((
                mtime,
                HubInfo {
                    pid,
                    http_port,
                    csrf_token: csrf,
                },
            ));
        }
    }
    hubs.sort_by(|a, b| b.0.cmp(&a.0));
    hubs.into_iter().next().map(|(_, h)| h)
}

/// Fast (<20ms, zero subprocess) conversation metadata lookup via direct Connect HTTP+JSON
/// against `127.0.0.1:<httpPort>`. Safe to call during cold-start background recovery.
pub fn fetch_conversation_meta_fast(user_home: &Path, conv_id: &str) -> Option<AntigravityConvMeta> {
    let hub = find_live_hub(user_home)?;
    let mut meta = AntigravityConvMeta {
        ls_pid: Some(hub.pid),
        ..Default::default()
    };

    let body = serde_json::json!({ "conversationId": conv_id }).to_string();
    if let Some(resp_json) = call_agy_connect_http(
        hub.http_port,
        &hub.csrf_token,
        "/product.v1.ConversationService/GetConversation",
        &body,
        120,
    ) {
        if let Ok(v) = serde_json::from_str::<Value>(&resp_json) {
            let conv = v.get("conversation").unwrap_or(&v);
            if let Some(parent) = conv
                .pointer("/metadata/parentConversationId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                meta.parent_conversation_id = Some(parent.to_string());
            }
            if let Some(root) = conv
                .pointer("/metadata/rootConversationId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                meta.root_conversation_id = Some(root.to_string());
            }
            if let Some(uri) = conv
                .pointer("/metadata/workspaceUris/0")
                .or_else(|| conv.pointer("/metadata/workspaces/0/workspaceFolderAbsoluteUri"))
                .or_else(|| conv.pointer("/metadata/workspaces/0/uri"))
                .and_then(Value::as_str)
            {
                meta.workspace_cwd = Some(file_uri_to_path(uri));
            }
            let title = conv
                .pointer("/annotations/title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    conv.pointer("/state/summary")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                });
            if let Some(t) = title {
                let clean = clean_display_text(t, 48);
                if !clean.is_empty() {
                    meta.title = Some(clean);
                }
            }
        }
    }

    Some(meta)
}

/// Query running Antigravity language server for conversation metadata (title, parentConversationId, rootConversationId, workspace, ls_pid).
/// Uses direct Connect HTTP+JSON against `127.0.0.1:<httpPort>` (fast, <20ms, zero subprocess overhead),
/// with optional fallback to `language_server.exe agentapi get-conversation-metadata` for workspace URIs.
pub fn fetch_conversation_meta(user_home: &Path, conv_id: &str) -> Option<AntigravityConvMeta> {
    let hub = find_live_hub(user_home)?;
    let mut meta = fetch_conversation_meta_fast(user_home, conv_id).unwrap_or(AntigravityConvMeta {
        ls_pid: Some(hub.pid),
        ..Default::default()
    });

    // 2. Also probe agentapi get-conversation-metadata if workspace_cwd is still unknown and exe exists
    if meta.workspace_cwd.is_none() {
        let exe = std::env::var("ANTIGRAVITY_AGENTAPI_EXE")
            .ok()
            .unwrap_or_else(|| r"D:\Antigravity\resources\bin\language_server.exe".to_string());
        if Path::new(&exe).exists() {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args(["agentapi", "get-conversation-metadata", conv_id])
                .env("ANTIGRAVITY_LS_ADDRESS", format!("127.0.0.1:{}", hub.http_port))
                .env("ANTIGRAVITY_CSRF_TOKEN", &hub.csrf_token);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            if let Ok(out) = cmd.output() {
                if out.status.success() {
                    if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                        let m = v
                            .pointer("/response/conversationMetadata/metadata")
                            .unwrap_or(&v);
                        if meta.parent_conversation_id.is_none() {
                            meta.parent_conversation_id = m
                                .get("parentConversationId")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string);
                        }
                        if meta.root_conversation_id.is_none() {
                            meta.root_conversation_id = m
                                .get("rootConversationId")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string);
                        }
                        if let Some(uri) = m
                            .pointer("/workspaceUris/0")
                            .or_else(|| m.pointer("/workspaces/0/uri"))
                            .or_else(|| m.pointer("/workspaces/0"))
                            .and_then(Value::as_str)
                        {
                            meta.workspace_cwd = Some(file_uri_to_path(uri));
                        }
                    }
                }
            }
        }
    }

    Some(meta)
}

fn file_uri_to_path(uri: &str) -> String {
    let s = uri.trim();
    if let Some(rest) = s.strip_prefix("file:///") {
        rest.replace("%20", " ").replace("%3A", ":").replace("%3a", ":")
    } else if let Some(rest) = s.strip_prefix("file://") {
        rest.replace("%20", " ")
    } else {
        s.to_string()
    }
}

fn call_agy_connect_http(
    port: u16,
    csrf_token: &str,
    path: &str,
    body: &str,
    timeout_ms: u64,
) -> Option<String> {
    let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().ok()?;
    let timeout = Duration::from_millis(timeout_ms);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nConnect-Protocol-Version: 1\r\nx-antigravity-csrf-token: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        path,
        port,
        csrf_token,
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).ok()?;
    let _ = stream.flush();
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp);
    let text = String::from_utf8_lossy(&resp);
    let status_line = text.lines().next().unwrap_or("");
    if !status_line.contains(" 200") {
        return None;
    }
    text.split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .or_else(|| text.split_once("\n\n").map(|(_, b)| b.to_string()))
}

/// Parse a line from Antigravity's `transcript.jsonl` (`brain/<conv-id>/.system_generated/logs/transcript.jsonl`).
pub fn parse_transcript_line(
    conv_id: &str,
    line: &str,
    workspace_cwd: Option<&str>,
) -> Option<AttentionEvent> {
    let meta = AntigravityConvMeta {
        workspace_cwd: workspace_cwd.map(ToString::to_string),
        ..Default::default()
    };
    parse_transcript_line_with_meta(conv_id, line, &meta)
}

pub fn parse_transcript_line_with_meta(
    conv_id: &str,
    line: &str,
    meta: &AntigravityConvMeta,
) -> Option<AttentionEvent> {
    let val: Value = serde_json::from_str(line).ok()?;
    let stype = val.get("type").and_then(Value::as_str)?;
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    let ts = parse_rfc3339_or_now(val.get("created_at").and_then(Value::as_str));

    match stype {
        "USER_INPUT" => {
            record_known_event("antigravity");
            let content = val.get("content").and_then(Value::as_str).unwrap_or("");
            let cleaned = clean_display_text(content, 48);
            if cleaned.is_empty() {
                return None;
            }
            let summary = clip_text(&cleaned, 26);
            Some(make_agy_ev(
                conv_id,
                meta,
                AgentMode::Think,
                summary,
                None,
                Some(clip_text(&cleaned, 32)),
                TITLE_PRIORITY_FIRST_PROMPT,
                ts,
            ))
        }
        "PLANNER_RESPONSE" => {
            record_known_event("antigravity");
            if let Some(calls) = val.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    if name == "ask_question" {
                        let q = call
                            .pointer("/arguments/questions/0/question")
                            .and_then(Value::as_str)
                            .map(|s| clip_text(s, 28))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "停下来等你选择".to_string());
                        return Some(make_agy_ev(conv_id, meta, AgentMode::Wait, q, None, None, 0, ts));
                    }
                    if name == "notify_user"
                        && call
                            .pointer("/arguments/BlockedOnUser")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        let msg = call
                            .pointer("/arguments/Message")
                            .and_then(Value::as_str)
                            .map(|s| clip_text(s, 28))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "停下来等你确认".to_string());
                        return Some(make_agy_ev(conv_id, meta, AgentMode::Wait, msg, None, None, 0, ts));
                    }
                    if matches!(name, "write_file" | "edit_file")
                        && call
                            .pointer("/arguments/ArtifactMetadata/RequestFeedback")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        return Some(make_agy_ev(
                            conv_id,
                            meta,
                            AgentMode::Wait,
                            "等待你审阅方案".to_string(),
                            None,
                            None,
                            0,
                            ts,
                        ));
                    }
                    if name == "update_focus" {
                        if let Some(focus) = call.pointer("/arguments/focus").and_then(Value::as_str) {
                            let clean = clip_text(focus, 26);
                            if !clean.is_empty() {
                                return Some(make_agy_ev(
                                    conv_id,
                                    meta,
                                    AgentMode::Hop,
                                    clean,
                                    None,
                                    None,
                                    0,
                                    ts,
                                ));
                            }
                        }
                    }
                }
                if !calls.is_empty() {
                    let first = calls[0]
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    return Some(make_agy_ev(
                        conv_id,
                        meta,
                        AgentMode::Hop,
                        format!("执行 {}", clip_text(first, 18)),
                        None,
                        None,
                        0,
                        ts,
                    ));
                }
            }
            // No tool calls -> final response to user
            let content = val.get("content").and_then(Value::as_str).unwrap_or("");
            let cleaned_last = clean_display_text(content, 160);
            if !cleaned_last.is_empty() {
                return Some(make_agy_ev(
                    conv_id,
                    meta,
                    AgentMode::Sleep,
                    "这一轮做完了".to_string(),
                    Some(cleaned_last),
                    None,
                    0,
                    ts,
                ));
            }
            None
        }
        "GENERIC" => {
            record_known_event("antigravity");
            match status {
                "RUNNING" => {
                    let content = val.get("content").and_then(Value::as_str).unwrap_or("");
                    let clean = clip_text(content, 24);
                    let label = if clean.is_empty() {
                        "运行中".to_string()
                    } else {
                        clean
                    };
                    Some(make_agy_ev(conv_id, meta, AgentMode::Hop, label, None, None, 0, ts))
                }
                "WAITING" | "WAITING_FOR_USER" => Some(make_agy_ev(
                    conv_id,
                    meta,
                    AgentMode::Wait,
                    "停下来等你确认".to_string(),
                    None,
                    None,
                    0,
                    ts,
                )),
                "CANCELED" => Some(make_agy_ev(
                    conv_id,
                    meta,
                    AgentMode::Sleep,
                    "本轮已取消".to_string(),
                    Some("本轮已取消".to_string()),
                    None,
                    0,
                    ts,
                )),
                _ => None, // DONE/ERROR tool outputs shouldn't clobber Wait/Sleep
            }
        }
        "ERROR_MESSAGE" => {
            record_known_event("antigravity");
            let msg = val
                .get("content")
                .and_then(Value::as_str)
                .map(|s| clip_text(s, 28))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "执行出错，本轮结束".to_string());
            Some(make_agy_ev(
                conv_id,
                meta,
                AgentMode::Sleep,
                msg.clone(),
                Some(msg),
                None,
                0,
                ts,
            ))
        }
        "SYSTEM_MESSAGE" | "CHECKPOINT" => {
            record_known_event("antigravity");
            None
        }
        other => {
            record_unknown_event("antigravity", other);
            None
        }
    }
}

fn make_agy_ev(
    conv_id: &str,
    meta: &AntigravityConvMeta,
    mode: AgentMode,
    label: String,
    last_message: Option<String>,
    fallback_title: Option<String>,
    fallback_prio: u8,
    timestamp: chrono::DateTime<chrono::Utc>,
) -> AttentionEvent {
    let parent_id = meta
        .parent_conversation_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|_| {
            meta.root_conversation_id
                .clone()
                .filter(|r| !r.is_empty() && r != conv_id)
                .or_else(|| meta.parent_conversation_id.clone())
        })
        .flatten();
    let is_sub = parent_id.is_some();

    let (title_hint, title_priority) = if is_sub {
        (None, 0)
    } else if let Some(t) = &meta.title {
        (Some(t.clone()), TITLE_PRIORITY_SESSION_TITLE)
    } else {
        (fallback_title, fallback_prio)
    };

    AttentionEvent {
        session_id: conv_id.to_string(),
        project_id: None,
        cwd: meta.workspace_cwd.clone(),
        harness: "antigravity".to_string(),
        mode,
        short: Some(clip_text(&label, 11)),
        label: Some(label.clone()),
        traj_text: if is_sub { None } else { Some(label) },
        parent_session_id: parent_id,
        subagent_done: is_sub && mode == AgentMode::Sleep,
        terminal: Some(TerminalTarget {
            kind: TerminalKind::Antigravity,
            pid: meta.ls_pid,
            cwd: meta.workspace_cwd.clone(),
            ..Default::default()
        }),
        source: Some("watcher".to_string()),
        remote_host: None,
        title_hint,
        title_priority,
        last_message: if is_sub { None } else { last_message },
        metadata_only: false,
        is_executor: false,
        timestamp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_update_focus_ask_question_canceled_and_subconv() {
        let focus = r#"{"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T03:00:00Z","tool_calls":[{"name":"update_focus","arguments":{"focus":"Running unit tests"}}]}"#;
        let ev = parse_transcript_line("conv-1", focus, Some(r"D:\Studio")).unwrap();
        assert_eq!(ev.harness, "antigravity");
        assert_eq!(ev.mode, AgentMode::Hop);
        assert_eq!(ev.label.as_deref(), Some("Running unit tests"));

        let ask = r#"{"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"ask_question","arguments":{"questions":[{"question":"选择方案?"}]}}]}"#;
        let ev2 = parse_transcript_line("conv-1", ask, Some(r"D:\Studio")).unwrap();
        assert_eq!(ev2.mode, AgentMode::Wait);
        assert_eq!(ev2.label.as_deref(), Some("选择方案?"));

        let cancel = r#"{"type":"GENERIC","status":"CANCELED","content":"Canceled"}"#;
        let ev3 = parse_transcript_line("conv-1", cancel, Some(r"D:\Studio")).unwrap();
        assert_eq!(ev3.mode, AgentMode::Sleep);

        let sub_meta = AntigravityConvMeta {
            workspace_cwd: Some(r"D:\Studio".into()),
            parent_conversation_id: Some("root-1".into()),
            root_conversation_id: Some("root-1".into()),
            title: None,
            ls_pid: Some(1234),
        };
        let sub_ev = parse_transcript_line_with_meta("sub-conv", focus, &sub_meta).unwrap();
        assert_eq!(sub_ev.parent_session_id.as_deref(), Some("root-1"));
        assert_eq!(sub_ev.session_id, "sub-conv");
    }
}
