use crate::adapters::{
    clean_display_text, clip_text, parse_rfc3339_or_now, record_known_event, record_unknown_event,
};
use crate::model::{
    AgentMode, AttentionEvent, TerminalTarget, TITLE_PRIORITY_FIRST_PROMPT,
    TITLE_PRIORITY_SESSION_TITLE,
};
use chrono::Utc;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Parse Codex `notify` hook JSON (passed as the last CLI argument by Codex).
/// Reads inherited dispatching parent session IDs (`CLAUDE_CODE_SESSION_ID`, `CLAUDE_SESSION_ID`,
/// `ANTIGRAVITY_CONVERSATION_ID`) so `codex exec` dispatched by another agent attaches as a subagent.
/// Verified exact Codex notify event types from `codex.exe`:
/// - `approval-requested`, `plan-mode-prompt`, `async-question`, `request_user_input`, `waiting-for-input` -> Wait
/// - `agent-turn-complete`, `turn-ended`, `task_complete` -> Sleep
pub fn parse_notify_payload(raw_json: &str, terminal: Option<TerminalTarget>) -> Option<AttentionEvent> {
    let env_nonempty = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let inherited_parent = env_nonempty("CLAUDE_CODE_SESSION_ID")
        .or_else(|| env_nonempty("CLAUDE_SESSION_ID"))
        .or_else(|| env_nonempty("ANTIGRAVITY_CONVERSATION_ID"));
    parse_notify_payload_with_parent(raw_json, terminal, inherited_parent)
}

pub fn parse_notify_payload_with_parent(
    raw_json: &str,
    terminal: Option<TerminalTarget>,
    inherited_parent: Option<String>,
) -> Option<AttentionEvent> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
    let cwd = val
        .get("cwd")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| terminal.as_ref().and_then(|t| t.cwd.clone()));
    let session_id = val
        .get("thread-id")
        .or_else(|| val.get("thread_id"))
        .or_else(|| val.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or("codex-session")
        .to_string();

    let raw_last = val
        .get("last-assistant-message")
        .or_else(|| val.get("last_assistant_message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cleaned_last = clean_display_text(raw_last, 160);

    let (mode, label, last_message) = match ev_type {
        "approval-requested"
        | "plan-mode-prompt"
        | "async-question"
        | "request_user_input"
        | "waiting-for-input" => {
            record_known_event("codex");
            let lbl = if cleaned_last.is_empty() {
                "Codex 停下来等你确认".to_string()
            } else {
                clip_text(&cleaned_last, 30)
            };
            (AgentMode::Wait, lbl, None)
        }
        "agent-turn-complete" | "turn-ended" | "task_complete" => {
            record_known_event("codex");
            let lm = if cleaned_last.is_empty() {
                None
            } else {
                Some(cleaned_last)
            };
            (AgentMode::Sleep, "本轮完成".to_string(), lm)
        }
        other => {
            if !other.is_empty() {
                record_unknown_event("codex", other);
            }
            return None;
        }
    };

    let is_exec_child = inherited_parent.is_some();
    let subagent_done = is_exec_child && mode == AgentMode::Sleep;

    Some(AttentionEvent {
        session_id,
        project_id: None,
        cwd,
        harness: "codex".to_string(),
        mode,
        short: Some(clip_text(&label, 11)),
        label: Some(label.clone()),
        traj_text: if is_exec_child { None } else { Some(label) },
        parent_session_id: inherited_parent,
        subagent_done,
        terminal,
        source: Some("hook".to_string()),
        remote_host: None,
        title_hint: None,
        title_priority: 0,
        last_message,
        metadata_only: false,
        is_executor: is_exec_child,
        timestamp: Utc::now(),
    })
}

/// Return true if a Codex user message block is an auto-injected system/context block
/// rather than the user's real task prompt.
pub fn is_codex_injected_block(text: &str) -> bool {
    let t = text.trim_start();
    if t.is_empty() {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    lower.starts_with("# agents.md instructions")
        || lower.starts_with("<environment_context")
        || lower.starts_with("<user_instructions")
        || lower.starts_with("<instructions")
        || lower.starts_with("<permissions")
        || lower.starts_with("<collaboration_mode")
        || lower.starts_with("<image")
        || lower.starts_with("</image")
        || lower.starts_with("<turn_aborted")
        || lower.starts_with("<system-reminder")
}

/// Extract a clean first-line title from a real Codex user prompt, skipping auto-injected blocks.
pub fn extract_first_prompt_title(raw: &str) -> Option<String> {
    if is_codex_injected_block(raw) {
        return None;
    }
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_codex_injected_block(trimmed) {
            continue;
        }
        let cleaned = clean_display_text(trimmed, 40);
        if !cleaned.is_empty() {
            return Some(cleaned);
        }
    }
    None
}

/// Find the `.codex` root directory containing `session_index.jsonl` for a given rollout path.
pub fn find_codex_root_for_path(path: &Path) -> Option<PathBuf> {
    for anc in path.ancestors() {
        if anc.join("session_index.jsonl").is_file() {
            return Some(anc.to_path_buf());
        }
        if anc
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| n.eq_ignore_ascii_case(".codex"))
            .unwrap_or(false)
        {
            return Some(anc.to_path_buf());
        }
    }
    None
}

/// Load `thread_name` entries from `~/.codex/session_index.jsonl`, skipping Guardian review threads.
pub fn load_session_index_titles(codex_root: &Path) -> HashMap<String, String> {
    use std::fs::File;
    use std::io::{BufRead, BufReader};

    let mut out = HashMap::new();
    let idx_path = codex_root.join("session_index.jsonl");
    let Ok(f) = File::open(&idx_path) else {
        return out;
    };
    let reader = BufReader::new(f);
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(id) = v.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let Some(raw_name) = v.get("thread_name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if id.is_empty() || raw_name.is_empty() {
            continue;
        }
        if raw_name.to_ascii_lowercase().starts_with("guardian review") {
            continue;
        }
        let clean = clean_display_text(raw_name, 48);
        if !clean.is_empty() {
            out.insert(id.to_string(), clean);
        }
    }
    out
}

/// Build a metadata-only title event for a Codex session's `thread_name` from `session_index.jsonl`.
pub fn make_session_title_event(meta: &CodexSessionMeta, thread_name: String) -> AttentionEvent {
    AttentionEvent {
        session_id: meta.session_id.clone(),
        project_id: None,
        cwd: Some(meta.cwd.clone()),
        harness: "codex".to_string(),
        mode: AgentMode::Think,
        short: None,
        label: None,
        traj_text: None,
        parent_session_id: meta.parent_thread_id.clone(),
        subagent_done: false,
        terminal: None,
        source: Some("watcher".to_string()),
        remote_host: None,
        title_hint: Some(thread_name),
        title_priority: TITLE_PRIORITY_SESSION_TITLE,
        last_message: None,
        metadata_only: true,
        is_executor: meta.is_exec,
        timestamp: Utc::now(),
    }
}

/// Metadata extracted from a Codex `rollout-*.jsonl` session header (`type == "session_meta"`).
#[derive(Debug, Clone)]
pub struct CodexSessionMeta {
    pub session_id: String,
    pub cwd: String,
    pub parent_thread_id: Option<String>,
    pub is_guardian: bool,
    pub is_exec: bool,
    pub agent_nickname: Option<String>,
}

pub fn parse_rollout_meta(line: &str) -> Option<CodexSessionMeta> {
    let val: Value = serde_json::from_str(line).ok()?;
    if val.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let payload = val.get("payload")?;
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/workspace/cwd").and_then(Value::as_str))?
        .to_string();
    let session_id = payload
        .get("id")
        .or_else(|| payload.get("session_id"))
        .and_then(Value::as_str)
        .unwrap_or("codex-rollout")
        .to_string();
    let parent_thread_id = payload
        .get("parent_thread_id")
        .or_else(|| payload.pointer("/source/subagent/thread_spawn/parent_thread_id"))
        .or_else(|| payload.pointer("/thread_source/subagent/thread_spawn/parent_thread_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);

    // Detect guardian review subthreads: `source.subagent.other == "guardian"` (or in thread_source)
    let is_guardian = is_guardian_source(payload.get("source"))
        || is_guardian_source(payload.get("thread_source"));

    // Detect non-interactive `codex exec` runs (`originator == "codex_exec"` or `source == "exec"`)
    let originator_exec = payload
        .get("originator")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("codex_exec"))
        .unwrap_or(false);
    let source_exec = payload
        .get("source")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("exec"))
        .unwrap_or(false);
    let is_exec = originator_exec || source_exec;

    let agent_nickname = payload
        .get("agent_nickname")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .pointer("/source/subagent/thread_spawn/agent_nickname")
                .and_then(Value::as_str)
        })
        .or_else(|| {
            payload
                .pointer("/thread_source/subagent/thread_spawn/agent_nickname")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Some(CodexSessionMeta {
        session_id,
        cwd,
        parent_thread_id,
        is_guardian,
        is_exec,
        agent_nickname,
    })
}

fn is_guardian_source(val: Option<&Value>) -> bool {
    let Some(v) = val else {
        return false;
    };
    if v.pointer("/subagent/other")
        .and_then(Value::as_str)
        .map(|s| s.eq_ignore_ascii_case("guardian"))
        .unwrap_or(false)
    {
        return true;
    }
    if v.as_str()
        .map(|s| s.eq_ignore_ascii_case("guardian"))
        .unwrap_or(false)
    {
        return true;
    }
    false
}

/// Notify can beat the watcher. UUIDv7 contains the creation time, so look only
/// in its local/UTC day and verify the exact header ID. No recursive hook scan.
pub(crate) fn notify_meta(home: &Path, sid: &str) -> Option<CodexSessionMeta> {
    let uuid = uuid::Uuid::parse_str(sid).ok()?;
    if uuid.get_version_num() != 7 { return None; }
    let millis = uuid.as_bytes()[..6].iter().fold(0i64, |n, &b| (n << 8) | i64::from(b));
    let at = chrono::DateTime::from_timestamp_millis(millis)?;
    let root = home.join(".codex").join("sessions");
    let suffix = format!("-{sid}.jsonl");
    let local = at.with_timezone(&chrono::Local).date_naive();
    let mut dates = vec![local];
    if local != at.date_naive() { dates.push(at.date_naive()); }
    for day in dates {
        let dir = root.join(day.format("%Y/%m/%d").to_string());
        let Ok(files) = std::fs::read_dir(dir) else { continue };
        for f in files.flatten() {
            let name = f.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("rollout-") && name.ends_with(&suffix) {
                if let Some(meta) = crate::store::read_first_codex_meta(&f.path()) {
                    if meta.session_id == sid { return Some(meta); }
                }
            }
        }
    }
    None
}

/// Resolve only a unique top-level Codex conversation for the target directory
/// whose `cwd` matches `target_cwd`, returning its `session_meta.payload.id`.
pub fn find_latest_rollout_session_for_cwd(
    codex_sessions_dir: &std::path::Path,
    target_cwd: &str,
) -> Option<String> {
    use std::fs::File;
    use std::io::{BufRead, BufReader};
    use std::time::SystemTime;

    let target_norm = crate::paths::normalize_path_key(target_cwd);
    if target_norm.is_empty() || !codex_sessions_dir.exists() {
        return None;
    }

    let mut files: Vec<(SystemTime, std::path::PathBuf)> = Vec::new();
    collect_rollout_files(codex_sessions_dir, &mut files);
    // Never choose a sibling window merely because it wrote more recently.
    files.retain(|(mtime, _)| mtime.elapsed().unwrap_or_default().as_secs() < 86400);

    let mut candidate = None;
    for (_, path) in files {
        let Ok(f) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(f);
        for line in reader.lines().take(5).flatten() {
            if let Some(meta) = parse_rollout_meta(&line) {
                if meta.parent_thread_id.is_some() || meta.is_guardian || meta.is_exec {
                    break;
                }
                let meta_norm = crate::paths::normalize_path_key(&meta.cwd);
                if meta_norm == target_norm {
                    if candidate.as_ref().is_some_and(|id| id != &meta.session_id) {
                        return None;
                    }
                    candidate = Some(meta.session_id);
                }
                break;
            }
        }
    }
    candidate
}

fn collect_rollout_files(
    dir: &std::path::Path,
    out: &mut Vec<(std::time::SystemTime, std::path::PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rollout_files(&path, out);
        } else if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                    out.push((mtime, path));
                }
            }
        }
    }
}

/// Parse an event line from `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`.
///
/// Verified against 651 real Codex rollout files:
/// - Guardian review subthreads (`is_guardian == true`) are completely suppressed.
/// - Non-guardian subthreads (`parent_thread_id.is_some()`) emit subagent rows attached to parent, never top-level agents.
/// - Exact wait tool names ONLY (`request_user_input`, `request_user_input_async`, `ask_user`); NO fuzzy `contains("ask")`!
/// - `turn_aborted` transitions to `Sleep`.
pub fn parse_rollout_line(line: &str, meta: &CodexSessionMeta) -> Option<AttentionEvent> {
    if meta.is_guardian {
        return None;
    }

    let val: Value = serde_json::from_str(line).ok()?;
    let rtype = val.get("type").and_then(Value::as_str)?;
    let ts = parse_rfc3339_or_now(val.get("timestamp").and_then(Value::as_str));

    match rtype {
        "session_meta"
        | "token_usage_record"
        | "inter_agent_communication_metadata"
        | "turn_context"
        | "world_state"
        | "compacted" => {
            record_known_event("codex");
            return None;
        }
        _ => {}
    }

    let payload = val.get("payload")?;

    match rtype {
        "event_msg" => {
            let ptype = payload.get("type").and_then(Value::as_str)?;
            match ptype {
                "task_started" => {
                    record_known_event("codex");
                    Some(make_codex_ev(
                        meta,
                        AgentMode::Think,
                        "开始新一轮任务".to_string(),
                        None,
                        None,
                        0,
                        ts,
                    ))
                }
                "task_complete" | "turn_complete" => {
                    record_known_event("codex");
                    let raw_msg = payload
                        .get("last_agent_message")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let cleaned_last = clean_display_text(raw_msg, 160);
                    Some(make_codex_ev(
                        meta,
                        AgentMode::Sleep,
                        "本轮完成".to_string(),
                        if cleaned_last.is_empty() {
                            None
                        } else {
                            Some(cleaned_last)
                        },
                        None,
                        0,
                        ts,
                    ))
                }
                "turn_aborted" => {
                    record_known_event("codex");
                    Some(make_codex_ev(
                        meta,
                        AgentMode::Sleep,
                        "本轮已中断".to_string(),
                        Some("本轮已中断".to_string()),
                        None,
                        0,
                        ts,
                    ))
                }
                "exec_approval_request"
                | "apply_patch_approval_request"
                | "request_user_input"
                | "request_permissions"
                | "elicitation_request" => {
                    record_known_event("codex");
                    let raw = payload
                        .get("reason")
                        .or_else(|| payload.get("command"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let cleaned = clean_display_text(raw, 22);
                    let label = if cleaned.is_empty() {
                        "停下来等你确认".to_string()
                    } else {
                        format!("请求确认：{}", cleaned)
                    };
                    Some(make_codex_ev(meta, AgentMode::Wait, label, None, None, 0, ts))
                }
                "agent_reasoning" => {
                    record_known_event("codex");
                    let text = payload
                        .get("text")
                        .and_then(Value::as_str)
                        .map(|s| clip_text(s, 24))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "思考中".to_string());
                    Some(make_codex_ev(meta, AgentMode::Think, text, None, None, 0, ts))
                }
                "user_message" => {
                    record_known_event("codex");
                    if meta.parent_thread_id.is_none() {
                        let raw = payload
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if let Some(title) = extract_first_prompt_title(raw) {
                            return Some(make_codex_ev(
                                meta,
                                AgentMode::Think,
                                clip_text(&title, 26),
                                None,
                                Some(title),
                                TITLE_PRIORITY_FIRST_PROMPT,
                                ts,
                            ));
                        }
                    }
                    None
                }
                "item_completed"
                | "token_count"
                | "thread_settings_applied"
                | "guardian_assessment"
                | "deprecation_notice"
                | "stream_error"
                | "patch_apply_begin"
                | "patch_apply_end"
                | "exec_command_begin"
                | "exec_command_end"
                | "mcp_tool_call_begin"
                | "mcp_tool_call_end"
                | "agent_message"
                | "agent_message_delta"
                | "agent_reasoning_delta"
                | "background_event"
                | "warning"
                | "error" => {
                    record_known_event("codex");
                    None
                }
                other => {
                    record_unknown_event("codex", other);
                    None
                }
            }
        }
        "response_item" => {
            let ptype = payload.get("type").and_then(Value::as_str)?;
            match ptype {
                "function_call" | "custom_tool_call" => {
                    record_known_event("codex");
                    let name = payload.get("name").and_then(Value::as_str).unwrap_or("tool");
                    // Exact tool names ONLY — never fuzzy `contains("ask")` (which falsely hits `followup_task`!)
                    let is_wait = matches!(
                        name,
                        "request_user_input" | "request_user_input_async" | "ask_user"
                    );
                    let label = if is_wait {
                        "停下来等你回答".to_string()
                    } else {
                        format!("执行 {}", clip_text(name, 18))
                    };
                    Some(make_codex_ev(
                        meta,
                        if is_wait { AgentMode::Wait } else { AgentMode::Hop },
                        label,
                        None,
                        None,
                        0,
                        ts,
                    ))
                }
                "reasoning" => {
                    record_known_event("codex");
                    let summary = payload
                        .pointer("/summary/0/text")
                        .and_then(Value::as_str)
                        .map(|s| clip_text(s, 24))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "思考中".to_string());
                    Some(make_codex_ev(meta, AgentMode::Think, summary, None, None, 0, ts))
                }
                "message" => {
                    record_known_event("codex");
                    let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                    if role == "user" && meta.parent_thread_id.is_none() {
                        let mut extracted: Option<String> = None;
                        if let Some(arr) = payload.get("content").and_then(Value::as_array) {
                            for block in arr {
                                if let Some(txt) = block.get("text").and_then(Value::as_str) {
                                    if let Some(t) = extract_first_prompt_title(txt) {
                                        extracted = Some(t);
                                        break;
                                    }
                                }
                            }
                        } else if let Some(txt) = payload.get("content").and_then(Value::as_str) {
                            extracted = extract_first_prompt_title(txt);
                        }
                        if let Some(title) = extracted {
                            return Some(make_codex_ev(
                                meta,
                                AgentMode::Think,
                                clip_text(&title, 26),
                                None,
                                Some(title),
                                TITLE_PRIORITY_FIRST_PROMPT,
                                ts,
                            ));
                        }
                    }
                    None
                }
                "custom_tool_call_output"
                | "function_call_output"
                | "agent_message"
                | "additional_tools"
                | "compaction"
                | "web_search_call"
                | "configuration_update"
                | "tool_search_call"
                | "tool_search_output" => {
                    record_known_event("codex");
                    None
                }
                other => {
                    record_unknown_event("codex", other);
                    None
                }
            }
        }
        other => {
            record_unknown_event("codex", other);
            None
        }
    }
}

fn make_codex_ev(
    meta: &CodexSessionMeta,
    mode: AgentMode,
    label: String,
    last_message: Option<String>,
    title_hint: Option<String>,
    title_priority: u8,
    timestamp: chrono::DateTime<Utc>,
) -> AttentionEvent {
    let is_sub = meta.parent_thread_id.is_some();
    let effective_label = if is_sub {
        if let Some(nick) = &meta.agent_nickname {
            format!("{} · {}", nick, clip_text(&label, 18))
        } else {
            label
        }
    } else {
        label
    };
    let subagent_done = is_sub && mode == AgentMode::Sleep;

    AttentionEvent {
        session_id: meta.session_id.clone(),
        project_id: None,
        cwd: Some(meta.cwd.clone()),
        harness: "codex".to_string(),
        mode,
        short: Some(clip_text(&effective_label, 11)),
        label: Some(effective_label.clone()),
        traj_text: if is_sub { None } else { Some(effective_label) },
        parent_session_id: meta.parent_thread_id.clone(),
        subagent_done,
        terminal: None,
        source: Some("watcher".to_string()),
        remote_host: None,
        title_hint: if is_sub { None } else { title_hint },
        title_priority: if is_sub { 0 } else { title_priority },
        last_message: if is_sub { None } else { last_message },
        metadata_only: false,
        is_executor: meta.is_exec,
        timestamp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_notify_turn_complete_and_approval() {
        let payload = r#"{
            "type": "agent-turn-complete",
            "thread-id": "thr-01",
            "cwd": "D:\\Billing-App",
            "last-assistant-message": "无刘海降级已完成，测试全部通过"
        }"#;
        let ev = parse_notify_payload_with_parent(payload, None, None).unwrap();
        assert_eq!(ev.harness, "codex");
        assert_eq!(ev.mode, AgentMode::Sleep);
        assert_eq!(ev.session_id, "thr-01");
        assert_eq!(
            ev.last_message.as_deref(),
            Some("无刘海降级已完成，测试全部通过")
        );

        let appr = r#"{"type":"approval-requested","thread-id":"thr-01","cwd":"D:\\Billing-App"}"#;
        let ev2 = parse_notify_payload(appr, None).unwrap();
        assert_eq!(ev2.mode, AgentMode::Wait);
    }

    #[test]
    fn parses_codex_rollout_meta_exact_tools_guardian_and_subthreads() {
        let meta_line = r#"{"timestamp":"2026-12-03T10:00:00Z","type":"session_meta","payload":{"id":"roll-1","cwd":"D:\\Studio"}}"#;
        let meta = parse_rollout_meta(meta_line).unwrap();
        assert_eq!(meta.cwd, r"D:\Studio");
        assert!(!meta.is_guardian);

        // followup_task MUST be Hop, NOT Wait!
        let ft = r#"{"type":"response_item","payload":{"type":"function_call","name":"followup_task"}}"#;
        assert_eq!(parse_rollout_line(ft, &meta).unwrap().mode, AgentMode::Hop);

        // request_user_input_async MUST be Wait!
        let ask = r#"{"type":"response_item","payload":{"type":"function_call","name":"request_user_input_async"}}"#;
        assert_eq!(parse_rollout_line(ask, &meta).unwrap().mode, AgentMode::Wait);

        // turn_aborted MUST be Sleep!
        let ab = r#"{"type":"event_msg","payload":{"type":"turn_aborted","reason":"user_interrupted"}}"#;
        assert_eq!(parse_rollout_line(ab, &meta).unwrap().mode, AgentMode::Sleep);

        // Guardian subthread MUST be completely suppressed!
        let gmeta_line = r#"{"type":"session_meta","payload":{"id":"g-1","parent_thread_id":"roll-1","cwd":"D:\\Studio","source":{"subagent":{"other":"guardian"}}}}"#;
        let gmeta = parse_rollout_meta(gmeta_line).unwrap();
        assert!(gmeta.is_guardian);
        let gdone = r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"{\"risk_level\":\"low\"}"}}"#;
        assert!(parse_rollout_line(gdone, &gmeta).is_none());

        // Normal spawned subthread MUST attach under parent_thread_id!
        let smeta_line = r#"{"type":"session_meta","payload":{"id":"sub-1","parent_thread_id":"roll-1","cwd":"D:\\Studio","agent_nickname":"Fermat","source":{"subagent":{"thread_spawn":{"agent_nickname":"Fermat"}}}}}"#;
        let smeta = parse_rollout_meta(smeta_line).unwrap();
        assert!(!smeta.is_guardian);
        let sev = parse_rollout_line(ft, &smeta).unwrap();
        assert_eq!(sev.parent_session_id.as_deref(), Some("roll-1"));
        assert!(sev.label.unwrap().contains("Fermat"));
    }
}
