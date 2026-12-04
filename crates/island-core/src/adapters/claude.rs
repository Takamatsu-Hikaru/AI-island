use crate::adapters::{
    clean_display_text, clip_text, parse_rfc3339_or_now, record_known_event, record_unknown_event,
};
use crate::model::{
    AgentMode, AttentionEvent, TerminalTarget, TITLE_PRIORITY_CLAUDE_AI,
    TITLE_PRIORITY_CLAUDE_CUSTOM, TITLE_PRIORITY_FIRST_PROMPT,
};
use chrono::Utc;
use serde_json::Value;

/// Parse a Claude Code Hook payload (received on stdin by `island hook claude <event>`).
///
/// Rules verified against real Claude Code behavior:
/// - `Notification` with `notification_type == "idle_prompt"` is IGNORED (Claude emits this after ~60s idle, NOT waiting).
/// - `PreToolUse` with `tool_name == "AskUserQuestion"` immediately enters `Wait`.
/// - `PermissionRequest` / `Notification` (`permission_prompt` | `elicitation_dialog`) -> `Wait`.
/// - `Stop` / `SessionEnd` -> `Sleep` (capturing cleaned `last_assistant_message`).
/// - `SubagentStart` / `SubagentStop` -> nested subagent under `parent_session_id`.
pub fn parse_hook_payload(
    event_hint: Option<&str>,
    raw_json: &str,
    mut terminal: Option<TerminalTarget>,
) -> Option<AttentionEvent> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    let event_name = val
        .get("hook_event_name")
        .and_then(Value::as_str)
        .or(event_hint)
        .unwrap_or("");
    let session_id = val
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("claude-session")
        .to_string();
    let cwd = val
        .get("cwd")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| terminal.as_ref().and_then(|t| t.cwd.clone()));

    // Prefer CLAUDE_PID from hook environment for OS process exit tracking
    if let Ok(pid_str) = std::env::var("CLAUDE_PID") {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            if pid > 0 {
                let t = terminal.get_or_insert_with(TerminalTarget::default);
                t.pid = Some(pid);
            }
        }
    }

    let mut last_message: Option<String> = None;
    let mut title_hint: Option<String> = None;
    let mut title_priority: u8 = 0;

    let (mode, short, label, parent_session_id, subagent_done) = match event_name {
        "SessionStart" => {
            record_known_event("claude");
            (
                AgentMode::Think,
                "已接入会话".to_string(),
                "会话启动，准备读取上下文".to_string(),
                None,
                false,
            )
        }
        "UserPromptSubmit" => {
            record_known_event("claude");
            let prompt = val.get("prompt").and_then(Value::as_str).unwrap_or("");
            let cleaned = clean_display_text(prompt, 48);
            if !cleaned.is_empty() {
                title_hint = Some(clip_text(&cleaned, 32));
                title_priority = TITLE_PRIORITY_FIRST_PROMPT;
            }
            let summary = if cleaned.is_empty() {
                "收到新指令".to_string()
            } else {
                clip_text(&cleaned, 26)
            };
            (
                AgentMode::Think,
                clip_text(&summary, 11),
                summary,
                None,
                false,
            )
        }
        "PreToolUse" => {
            record_known_event("claude");
            let tool = val.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
            let detail = summarize_claude_tool(tool, val.get("tool_input"));
            let is_ask = tool.eq_ignore_ascii_case("AskUserQuestion");
            (
                if is_ask { AgentMode::Wait } else { AgentMode::Hop },
                clip_text(&detail, 11),
                detail,
                None,
                false,
            )
        }
        "PostToolUse" => {
            record_known_event("claude");
            let tool = val.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
            let detail = format!("消化 {} 结果", clean_display_text(tool, 16));
            (
                AgentMode::Think,
                clip_text(&detail, 11),
                detail,
                None,
                false,
            )
        }
        "PermissionRequest" => {
            record_known_event("claude");
            let tool = val.get("tool_name").and_then(Value::as_str).unwrap_or("操作");
            let detail = format!("请求确认：{}", summarize_claude_tool(tool, val.get("tool_input")));
            (
                AgentMode::Wait,
                clip_text(&detail, 11),
                detail,
                None,
                false,
            )
        }
        "Notification" => {
            record_known_event("claude");
            let ntype = val
                .get("notification_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            // idle_prompt fires ~60s after Claude goes idle; NEVER treat as "Wait"!
            if ntype == "idle_prompt" {
                return None;
            }
            let is_wait = matches!(ntype, "permission_prompt" | "elicitation_dialog");
            if !is_wait {
                return None;
            }
            let msg = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("停下来等你确认");
            let cleaned = clean_display_text(msg, 34);
            let label = if cleaned.is_empty() {
                "停下来等你确认".to_string()
            } else {
                cleaned
            };
            (AgentMode::Wait, clip_text(&label, 11), label, None, false)
        }
        "Stop" | "SessionEnd" => {
            record_known_event("claude");
            let raw_last = val
                .get("last_assistant_message")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut cleaned_last = clean_display_text(raw_last, 160);
            if cleaned_last.is_empty() {
                if let Some(tp) = val.get("transcript_path").and_then(Value::as_str) {
                    if let Some(tail_msg) = read_last_assistant_message_from_transcript(std::path::Path::new(tp)) {
                        cleaned_last = tail_msg;
                    }
                }
            }
            if !cleaned_last.is_empty() {
                last_message = Some(cleaned_last);
            }
            (
                AgentMode::Sleep,
                "这一轮做完了".to_string(),
                "这一轮做完了".to_string(),
                None,
                false,
            )
        }
        "SubagentStart" => {
            record_known_event("claude");
            let sub_id = val
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("sub")
                .to_string();
            let sub_type = val
                .get("agent_type")
                .and_then(Value::as_str)
                .unwrap_or("子任务");
            let label = clean_display_text(sub_type, 24);
            let label = if label.is_empty() { "子任务".to_string() } else { label };
            return Some(AttentionEvent {
                session_id: sub_id,
                project_id: None,
                cwd,
                harness: "claude".to_string(),
                mode: AgentMode::Hop,
                short: Some(clip_text(&label, 11)),
                label: Some(label),
                traj_text: None,
                parent_session_id: Some(session_id),
                subagent_done: false,
                terminal,
                source: Some("hook".to_string()),
                remote_host: None,
                title_hint: None,
                title_priority: 0,
                last_message: None,
                metadata_only: false,
                is_executor: false,
                timestamp: Utc::now(),
            });
        }
        "SubagentStop" => {
            record_known_event("claude");
            let sub_id = val
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("sub")
                .to_string();
            return Some(AttentionEvent {
                session_id: sub_id,
                project_id: None,
                cwd,
                harness: "claude".to_string(),
                mode: AgentMode::Sleep,
                short: Some("子任务完成".to_string()),
                label: Some("子任务完成".to_string()),
                traj_text: None,
                parent_session_id: Some(session_id),
                subagent_done: true,
                terminal,
                source: Some("hook".to_string()),
                remote_host: None,
                title_hint: None,
                title_priority: 0,
                last_message: None,
                metadata_only: false,
                is_executor: false,
                timestamp: Utc::now(),
            });
        }
        other => {
            if !other.is_empty() {
                record_unknown_event("claude", other);
            }
            return None;
        }
    };

    Some(AttentionEvent {
        session_id,
        project_id: None,
        cwd,
        harness: "claude".to_string(),
        mode,
        short: Some(short),
        label: Some(label.clone()),
        traj_text: Some(label),
        parent_session_id,
        subagent_done,
        terminal,
        source: Some("hook".to_string()),
        remote_host: None,
        title_hint,
        title_priority,
        last_message,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    })
}

/// Parse a single line from Claude Code's session `.jsonl` transcript (watcher & replay).
/// `is_subagent_file` must be true when reading from `*/subagents/agent-*.jsonl`.
pub fn parse_transcript_line(line: &str, fallback_cwd: Option<&str>) -> Option<AttentionEvent> {
    parse_transcript_line_with_context(line, fallback_cwd, false, None)
}

pub fn parse_transcript_line_with_context(
    line: &str,
    fallback_cwd: Option<&str>,
    is_subagent_file: bool,
    fallback_subagent_id: Option<&str>,
) -> Option<AttentionEvent> {
    let val: Value = serde_json::from_str(line).ok()?;
    let sid = val
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("claude-transcript")
        .to_string();
    let cwd = val
        .get("cwd")
        .and_then(Value::as_str)
        .or_else(|| {
            val.pointer("/attachment/snapshot/workingDirectory")
                .and_then(Value::as_str)
        })
        .or(fallback_cwd)
        .map(ToString::to_string);
    let ts = parse_rfc3339_or_now(val.get("timestamp").and_then(Value::as_str));

    let rtype = match val.get("type").and_then(Value::as_str) {
        Some(t) => t,
        None => return None,
    };

    // Title metadata records (never alter session mode!)
    match rtype {
        "custom-title" => {
            record_known_event("claude");
            let t = val
                .get("customTitle")
                .and_then(Value::as_str)
                .map(|s| clean_display_text(s, 48))
                .filter(|s| !s.is_empty())?;
            return Some(make_metadata_event(sid, cwd, Some(t), TITLE_PRIORITY_CLAUDE_CUSTOM, None, ts));
        }
        "ai-title" => {
            record_known_event("claude");
            let t = val
                .get("aiTitle")
                .and_then(Value::as_str)
                .map(|s| clean_display_text(s, 48))
                .filter(|s| !s.is_empty())?;
            return Some(make_metadata_event(sid, cwd, Some(t), TITLE_PRIORITY_CLAUDE_AI, None, ts));
        }
        "api-request"
        | "api-request-blob"
        | "api-request-shape"
        | "last-prompt"
        | "atis-latch"
        | "session-owner"
        | "attachment"
        | "queue-operation"
        | "mode"
        | "agent-name"
        | "file-history-snapshot"
        | "isolation-latch"
        | "file-history-delta"
        | "frame-link"
        | "tools-used"
        | "system"
        | "artifact-autoreact-ledger"
        | "cost-state"
        | "permission-mode"
        | "artifact-comment-monitor"
        | "fork-context-ref"
        | "progress"
        | "summary" => {
            record_known_event("claude");
            return None;
        }
        _ => {}
    }

    let is_sidechain = is_subagent_file
        || val
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let subagent_id = if is_sidechain {
        Some(
            val.get("agentId")
                .and_then(Value::as_str)
                .or(fallback_subagent_id)
                .unwrap_or("sidechain")
                .to_string(),
        )
    } else {
        None
    };

    match rtype {
        "user" => {
            record_known_event("claude");
            if is_sidechain || is_subagent_file {
                return None; // Sidechain/subagent user & tool_result lines never alter parent state
            }
            let content = val.pointer("/message/content");
            // Check for user interruption: `[Request interrupted by user`
            let raw_text = extract_claude_user_text(content);
            if raw_text.contains("[Request interrupted by user") {
                return Some(AttentionEvent {
                    session_id: sid,
                    project_id: None,
                    cwd,
                    harness: "claude".to_string(),
                    mode: AgentMode::Sleep,
                    short: Some("已中断".to_string()),
                    label: Some("用户已中断本轮".to_string()),
                    traj_text: Some("用户已中断本轮".to_string()),
                    parent_session_id: None,
                    subagent_done: false,
                    terminal: None,
                    source: Some("watcher".to_string()),
                    remote_host: None,
                    title_hint: None,
                    title_priority: 0,
                    last_message: Some("用户已中断本轮".to_string()),
                    metadata_only: false,
                    is_executor: false,
                    timestamp: ts,
                });
            }

            // tool_result means a tool just returned; agent is thinking next step (not a new user prompt!)
            if is_tool_result_content(content) {
                return Some(AttentionEvent {
                    session_id: sid,
                    project_id: None,
                    cwd,
                    harness: "claude".to_string(),
                    mode: AgentMode::Think,
                    short: Some("消化工具结果".to_string()),
                    label: Some("消化工具结果".to_string()),
                    traj_text: None,
                    parent_session_id: None,
                    subagent_done: false,
                    terminal: None,
                    source: Some("watcher".to_string()),
                    remote_host: None,
                    title_hint: None,
                    title_priority: 0,
                    last_message: None,
                    metadata_only: false,
                    is_executor: false,
                    timestamp: ts,
                });
            }

            let cleaned = clean_display_text(&raw_text, 48);
            if cleaned.is_empty() {
                return None;
            }
            let summary = clip_text(&cleaned, 26);
            Some(AttentionEvent {
                session_id: sid,
                project_id: None,
                cwd,
                harness: "claude".to_string(),
                mode: AgentMode::Think,
                short: Some(clip_text(&summary, 11)),
                label: Some(summary.clone()),
                traj_text: Some(summary),
                parent_session_id: None,
                subagent_done: false,
                terminal: None,
                source: Some("watcher".to_string()),
                remote_host: None,
                title_hint: Some(clip_text(&cleaned, 32)),
                title_priority: TITLE_PRIORITY_FIRST_PROMPT,
                last_message: None,
                metadata_only: false,
                is_executor: false,
                timestamp: ts,
            })
        }
        "assistant" => {
            record_known_event("claude");
            let content = val.pointer("/message/content").and_then(Value::as_array)?;
            // Check for tool_use first -> Wait (AskUserQuestion) or Hop
            for block in content {
                if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let tool = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let detail = summarize_claude_tool(tool, block.get("input"));
                    let is_ask = tool.eq_ignore_ascii_case("AskUserQuestion");
                    if let Some(sub_id) = subagent_id {
                        let is_handback = tool.eq_ignore_ascii_case("SubagentHandback")
                            || tool.eq_ignore_ascii_case("AgentHandback");
                        return Some(AttentionEvent {
                            session_id: sub_id,
                            project_id: None,
                            cwd,
                            harness: "claude".to_string(),
                            mode: if is_handback {
                                AgentMode::Sleep
                            } else {
                                AgentMode::Hop
                            },
                            short: Some(if is_handback {
                                "子任务完成".to_string()
                            } else {
                                clip_text(&detail, 11)
                            }),
                            label: Some(if is_handback {
                                "子任务完成".to_string()
                            } else {
                                detail
                            }),
                            traj_text: None,
                            parent_session_id: Some(sid),
                            subagent_done: is_handback,
                            terminal: None,
                            source: Some("watcher".to_string()),
                            remote_host: None,
                            title_hint: None,
                            title_priority: 0,
                            last_message: None,
                            metadata_only: false,
                            is_executor: false,
                            timestamp: ts,
                        });
                    }
                    return Some(AttentionEvent {
                        session_id: sid,
                        project_id: None,
                        cwd,
                        harness: "claude".to_string(),
                        mode: if is_ask { AgentMode::Wait } else { AgentMode::Hop },
                        short: Some(clip_text(&detail, 11)),
                        label: Some(detail.clone()),
                        traj_text: Some(detail),
                        parent_session_id: None,
                        subagent_done: false,
                        terminal: None,
                        source: Some("watcher".to_string()),
                        remote_host: None,
                        title_hint: None,
                        title_priority: 0,
                        last_message: None,
                        metadata_only: false,
                        is_executor: false,
                        timestamp: ts,
                    });
                }
            }

            let stop_reason = val
                .pointer("/message/stop_reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = content
                .iter()
                .filter_map(|b| {
                    if b.get("type").and_then(Value::as_str) == Some("text") {
                        b.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");

            if matches!(stop_reason, "end_turn" | "stop_sequence") {
                let cleaned_last = clean_display_text(&text, 160);
                if let Some(sub_id) = subagent_id {
                    return Some(AttentionEvent {
                        session_id: sub_id,
                        project_id: None,
                        cwd,
                        harness: "claude".to_string(),
                        mode: AgentMode::Sleep,
                        short: Some("子任务完成".to_string()),
                        label: Some("子任务完成".to_string()),
                        traj_text: None,
                        parent_session_id: Some(sid),
                        subagent_done: true,
                        terminal: None,
                        source: Some("watcher".to_string()),
                        remote_host: None,
                        title_hint: None,
                        title_priority: 0,
                        last_message: None,
                        metadata_only: false,
                        is_executor: false,
                        timestamp: ts,
                    });
                }
                return Some(AttentionEvent {
                    session_id: sid,
                    project_id: None,
                    cwd,
                    harness: "claude".to_string(),
                    mode: AgentMode::Sleep,
                    short: Some("这一轮做完了".to_string()),
                    label: Some("这一轮做完了".to_string()),
                    traj_text: Some("这一轮做完了".to_string()),
                    parent_session_id: None,
                    subagent_done: false,
                    terminal: None,
                    source: Some("watcher".to_string()),
                    remote_host: None,
                    title_hint: None,
                    title_priority: 0,
                    last_message: if cleaned_last.is_empty() {
                        None
                    } else {
                        Some(cleaned_last)
                    },
                    metadata_only: false,
                    is_executor: false,
                    timestamp: ts,
                });
            }

            // Thinking block without tool_use or end_turn
            let has_thinking = content
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("thinking"));
            if has_thinking && !is_sidechain {
                return Some(AttentionEvent {
                    session_id: sid,
                    project_id: None,
                    cwd,
                    harness: "claude".to_string(),
                    mode: AgentMode::Think,
                    short: Some("思考中".to_string()),
                    label: Some("思考中".to_string()),
                    traj_text: None,
                    parent_session_id: None,
                    subagent_done: false,
                    terminal: None,
                    source: Some("watcher".to_string()),
                    remote_host: None,
                    title_hint: None,
                    title_priority: 0,
                    last_message: None,
                    metadata_only: false,
                    is_executor: false,
                    timestamp: ts,
                });
            }
            None
        }
        other => {
            record_unknown_event("claude", other);
            None
        }
    }
}

fn read_last_assistant_message_from_transcript(path: &std::path::Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let lines = crate::replay::read_tail_lines(path, 32 * 1024);
    for line in lines.iter().rev() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if val.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(content) = val.pointer("/message/content").and_then(Value::as_array) else {
            continue;
        };
        let text = content
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    b.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let cleaned = clean_display_text(&text, 160);
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    None
}

fn make_metadata_event(
    session_id: String,
    cwd: Option<String>,
    title_hint: Option<String>,
    title_priority: u8,
    last_message: Option<String>,
    timestamp: chrono::DateTime<Utc>,
) -> AttentionEvent {
    AttentionEvent {
        session_id,
        project_id: None,
        cwd,
        harness: "claude".to_string(),
        mode: AgentMode::Think,
        short: None,
        label: None,
        traj_text: None,
        parent_session_id: None,
        subagent_done: false,
        terminal: None,
        source: Some("watcher".to_string()),
        remote_host: None,
        title_hint,
        title_priority,
        last_message,
        metadata_only: true,
        is_executor: false,
        timestamp,
    }
}

fn extract_claude_user_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    b.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_tool_result_content(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Array(arr)) => {
            !arr.is_empty()
                && arr
                    .iter()
                    .all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        }
        _ => false,
    }
}

fn summarize_claude_tool(tool: &str, input: Option<&Value>) -> String {
    match tool {
        "Bash" => {
            if let Some(cmd) = input.and_then(|v| v.get("command")).and_then(Value::as_str) {
                format!("跑命令 {}", clip_text(cmd, 20))
            } else {
                "跑终端命令".to_string()
            }
        }
        "Edit" | "Write" | "MultiEdit" => {
            if let Some(fp) = input.and_then(|v| v.get("file_path")).and_then(Value::as_str) {
                let base = std::path::Path::new(fp)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| fp.to_string());
                format!("改 {}", clip_text(&base, 18))
            } else {
                "改代码文件".to_string()
            }
        }
        "Read" | "Grep" | "Glob" => {
            if let Some(fp) = input
                .and_then(|v| v.get("file_path").or_else(|| v.get("pattern")))
                .and_then(Value::as_str)
            {
                let base = std::path::Path::new(fp)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| fp.to_string());
                format!("读 {}", clip_text(&base, 18))
            } else {
                "读代码结构".to_string()
            }
        }
        "AskUserQuestion" => {
            if let Some(q) = input
                .and_then(|v| v.pointer("/questions/0/question"))
                .and_then(Value::as_str)
            {
                let clean = clip_text(q, 26);
                if !clean.is_empty() {
                    return clean;
                }
            }
            "停下来向你提问".to_string()
        }
        other => format!("调用 {}", clip_text(other, 16)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_permission_request_and_ask_user_as_wait_and_ignores_idle_prompt() {
        let sample = r#"{
            "session_id": "abc-123",
            "cwd": "C:\\Users\\user\\code\\billing",
            "hook_event_name": "PermissionRequest",
            "tool_name": "Bash",
            "tool_input": { "command": "rm -rf migrations" }
        }"#;
        let ev = parse_hook_payload(None, sample, None).unwrap();
        assert_eq!(ev.harness, "claude");
        assert_eq!(ev.mode, AgentMode::Wait);
        assert!(ev.label.unwrap().contains("rm -rf migrations"));

        let ask = r#"{
            "session_id": "abc-123",
            "cwd": "C:\\Users\\user\\code\\billing",
            "hook_event_name": "PreToolUse",
            "tool_name": "AskUserQuestion",
            "tool_input": { "questions": [{"question": "选方案 A 还是 B？"}] }
        }"#;
        let ev_ask = parse_hook_payload(None, ask, None).unwrap();
        assert_eq!(ev_ask.mode, AgentMode::Wait);

        // idle_prompt MUST be ignored!
        let idle = r#"{
            "session_id": "abc-123",
            "cwd": "C:\\Users\\user\\code\\billing",
            "hook_event_name": "Notification",
            "notification_type": "idle_prompt",
            "message": "Claude is waiting for your input"
        }"#;
        assert!(parse_hook_payload(None, idle, None).is_none());
    }

    #[test]
    fn parses_stop_subagent_and_interrupted_events() {
        let stop = r###"{
            "session_id": "abc-123",
            "cwd": "C:\\Users\\user\\code\\billing",
            "hook_event_name": "Stop",
            "last_assistant_message": "## 退款逻辑修好\n**测试通过**"
        }"###;
        let ev = parse_hook_payload(None, stop, None).unwrap();
        assert_eq!(ev.mode, AgentMode::Sleep);
        assert_eq!(ev.short.as_deref(), Some("这一轮做完了"));
        assert_eq!(ev.label.as_deref(), Some("这一轮做完了"));
        assert_eq!(ev.last_message.as_deref(), Some("退款逻辑修好 测试通过"));

        let inter = r#"{"type":"user","isSidechain":false,"sessionId":"s1","cwd":"D:\\Studio","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
        let ev_int = parse_transcript_line(inter, None).unwrap();
        assert_eq!(ev_int.mode, AgentMode::Sleep);
    }

    #[test]
    fn parses_real_transcript_user_and_tool_use() {
        let line = r#"{"type":"assistant","sessionId":"s1","cwd":"D:\\Studio","message":{"role":"assistant","content":[{"type":"tool_use","name":"Edit","input":{"file_path":"D:\\Studio\\src\\main.rs"}}]}}"#;
        let ev = parse_transcript_line(line, None).unwrap();
        assert_eq!(ev.mode, AgentMode::Hop);
        assert!(ev.label.unwrap().contains("main.rs"));
    }
}
