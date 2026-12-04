use crate::adapters::{
    clean_display_text, clip_text, parse_epoch_ms_or_now, record_known_event, record_unknown_event,
};
use crate::model::{
    AgentMode, AttentionEvent, TerminalTarget, TITLE_PRIORITY_FIRST_PROMPT,
    TITLE_PRIORITY_SESSION_TITLE,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAX_DSH_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024; // 64 MB safety cap

#[derive(Debug, Clone, Default)]
pub struct DshSessionMeta {
    pub session_id: String,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub last_assistant_text: Option<String>,
}

/// Decompress a DeepSeek Harness `.jsonl.zstd` file into UTF-8 text (bounded by `MAX_DSH_DECOMPRESSED_BYTES`).
/// Handles **concatenated multi-frame zstd streams** (DeepSeek Harness appends each record as its own zstd frame!).
pub fn decompress_zstd_file(path: &Path) -> Result<String> {
    use std::io::{BufRead, BufReader};
    let f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::new(f);
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];

    loop {
        if out.len() >= MAX_DSH_DECOMPRESSED_BYTES {
            break;
        }
        // Check for EOF before starting the next zstd frame
        let peek = reader.fill_buf()?;
        if peek.is_empty() {
            break;
        }
        let mut decoder = match ruzstd::decoding::StreamingDecoder::new(&mut reader) {
            Ok(d) => d,
            Err(_) if !out.is_empty() => break, // Trailing partial frame while DSH is mid-write
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "zstd header error in {}: {}",
                    path.display(),
                    e
                ))
            }
        };
        loop {
            match decoder.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if out.len() + n > MAX_DSH_DECOMPRESSED_BYTES {
                        let take = MAX_DSH_DECOMPRESSED_BYTES.saturating_sub(out.len());
                        out.extend_from_slice(&buf[..take]);
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(_) if !out.is_empty() => break,
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Read all lines from either a `.jsonl.zstd` / `.zst` file or a plain `.jsonl` file.
pub fn read_dsh_lines(path: &Path) -> Result<Vec<String>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = if ext == "zstd" || ext == "zst" {
        decompress_zstd_file(path)?
    } else {
        std::fs::read_to_string(path)?
    };
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToString::to_string)
        .collect())
}

/// Parse a real DeepSeek Harness v4 record line (`session.v4.jsonl.zstd`) updating `meta` in place.
///
/// Verified against all 11 real `~/.dsh/sessions/*/session-*/session.v4.jsonl.zstd` files:
/// - `session`: captures `id` and `cwd`
/// - `session/title`: captures `data.title` (metadata_only update)
/// - `turn/start`, `step/start`: Think
/// - `user/message`: Think + first-prompt title candidate
/// - `tool/call`: Wait if ask/approval tool, otherwise Hop (`data.name`)
/// - `job/registered`: Hop (`data.label`)
/// - `job/settled`, `tool/result`: Think
/// - `assistant/message`: captures cleaned assistant text for `last_message`
/// - `turn/end`: Sleep (with `last_message` or completion/error reason)
pub fn parse_dsh_v4_line(line: &str, meta: &mut DshSessionMeta) -> Option<AttentionEvent> {
    let val: Value = serde_json::from_str(line).ok()?;
    let rtype = val.get("type").and_then(Value::as_str)?;
    let ts = parse_epoch_ms_or_now(
        val.get("time")
            .or_else(|| val.get("createdAt"))
            .and_then(Value::as_i64),
    );
    let data = val.get("data");

    match rtype {
        "session" => {
            record_known_event("deepseek");
            if let Some(id) = val.get("id").and_then(Value::as_str) {
                if !id.trim().is_empty() {
                    meta.session_id = id.to_string();
                }
            }
            if let Some(cwd) = val.get("cwd").and_then(Value::as_str) {
                if !cwd.trim().is_empty() {
                    meta.cwd = Some(cwd.to_string());
                }
            }
            None
        }
        "session/title" => {
            record_known_event("deepseek");
            let title = data
                .and_then(|d| d.get("title"))
                .and_then(Value::as_str)
                .map(|s| clean_display_text(s, 48))
                .filter(|s| !s.is_empty())?;
            meta.title = Some(title.clone());
            Some(AttentionEvent {
                session_id: sid_or_default(meta),
                project_id: None,
                cwd: meta.cwd.clone(),
                harness: "deepseek".to_string(),
                mode: AgentMode::Think,
                short: None,
                label: None,
                traj_text: None,
                parent_session_id: None,
                subagent_done: false,
                terminal: Some(TerminalTarget {
                    cwd: meta.cwd.clone(),
                    ..Default::default()
                }),
                source: Some("watcher".to_string()),
                remote_host: None,
                title_hint: Some(title),
                title_priority: TITLE_PRIORITY_SESSION_TITLE,
                last_message: None,
                metadata_only: true,
                is_executor: false,
                timestamp: ts,
            })
        }
        "turn/start" => {
            record_known_event("deepseek");
            Some(make_dsh_ev(
                meta,
                AgentMode::Think,
                "开始新一轮任务".to_string(),
                None,
                None,
                0,
                ts,
            ))
        }
        "user/message" => {
            record_known_event("deepseek");
            let text = extract_dsh_content(data.and_then(|d| d.get("content")));
            let trimmed = text.trim();
            // Skip harness-injected system reminders inside user/message envelopes
            if trimmed.starts_with("<system-reminder>")
                || trimmed.starts_with("Time sampled while preparing")
            {
                return None;
            }
            let cleaned = clean_display_text(trimmed, 48);
            if cleaned.is_empty() {
                return None;
            }
            let summary = clip_text(&cleaned, 26);
            Some(make_dsh_ev(
                meta,
                AgentMode::Think,
                summary,
                None,
                Some(clip_text(&cleaned, 32)),
                TITLE_PRIORITY_FIRST_PROMPT,
                ts,
            ))
        }
        "step/start" => {
            record_known_event("deepseek");
            None // Avoid spamming redundant Think on every step inside a turn
        }
        "tool/call" => {
            record_known_event("deepseek");
            let name = data
                .and_then(|d| d.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let is_wait = matches!(
                name,
                "ask_user" | "request_user_input" | "request_approval" | "ask_question"
            );
            let label = if is_wait {
                "停下来等你回答".to_string()
            } else {
                format!("执行 {}", clip_text(name, 18))
            };
            Some(make_dsh_ev(
                meta,
                if is_wait { AgentMode::Wait } else { AgentMode::Hop },
                label,
                None,
                None,
                0,
                ts,
            ))
        }
        "approval/request" | "permission/request" => {
            record_known_event("deepseek");
            Some(make_dsh_ev(
                meta,
                AgentMode::Wait,
                "停下来等你确认".to_string(),
                None,
                None,
                0,
                ts,
            ))
        }
        "job/registered" => {
            record_known_event("deepseek");
            let raw = data
                .and_then(|d| d.get("label"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let clean = clip_text(raw, 22);
            let label = if clean.is_empty() {
                "跑命令".to_string()
            } else {
                format!("跑 {}", clean)
            };
            Some(make_dsh_ev(meta, AgentMode::Hop, label, None, None, 0, ts))
        }
        "job/settled" | "tool/result" => {
            record_known_event("deepseek");
            Some(make_dsh_ev(
                meta,
                AgentMode::Think,
                "消化工具结果".to_string(),
                None,
                None,
                0,
                ts,
            ))
        }
        "assistant/message" => {
            record_known_event("deepseek");
            let content = data.and_then(|d| d.pointer("/message/content"));
            let text = extract_dsh_content(content);
            let cleaned = clean_display_text(&text, 160);
            if !cleaned.is_empty() {
                meta.last_assistant_text = Some(cleaned);
            }
            None
        }
        "turn/end" => {
            record_known_event("deepseek");
            let reason_kind = data
                .and_then(|d| d.pointer("/reason/kind"))
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let last_msg = meta.last_assistant_text.clone().filter(|s| !s.is_empty());
            let label = match reason_kind {
                "aborted" | "cancelled" | "interrupted" => "本轮已中断".to_string(),
                "error" => last_msg
                    .as_deref()
                    .map(|s| clip_text(s, 28))
                    .unwrap_or_else(|| "本轮异常结束".to_string()),
                _ => "本轮完成".to_string(),
            };
            Some(make_dsh_ev(
                meta,
                AgentMode::Sleep,
                label.clone(),
                last_msg,
                None,
                0,
                ts,
            ))
        }
        "permission/preset"
        | "sandbox/mode"
        | "approval/policy"
        | "model/selection"
        | "agent/inbox/spliced"
        | "system/message"
        | "request/header"
        | "request/context"
        | "session/title-llm-request"
        | "assistant/attempt"
        | "step/end"
        | "command/run"
        | "command/done"
        | "llm/retry"
        | "llm/retry-started"
        | "session-log-deepseek/delivery-accepted" => {
            record_known_event("deepseek");
            None
        }
        other => {
            record_unknown_event("deepseek", other);
            None
        }
    }
}

fn sid_or_default(meta: &DshSessionMeta) -> String {
    if meta.session_id.is_empty() {
        "dsh-session".to_string()
    } else {
        meta.session_id.clone()
    }
}

fn extract_dsh_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn make_dsh_ev(
    meta: &DshSessionMeta,
    mode: AgentMode,
    label: String,
    last_message: Option<String>,
    title_hint: Option<String>,
    title_priority: u8,
    timestamp: chrono::DateTime<chrono::Utc>,
) -> AttentionEvent {
    AttentionEvent {
        session_id: sid_or_default(meta),
        project_id: None,
        cwd: meta.cwd.clone(),
        harness: "deepseek".to_string(),
        mode,
        short: Some(clip_text(&label, 11)),
        label: Some(label.clone()),
        traj_text: Some(label),
        parent_session_id: None,
        subagent_done: false,
        terminal: Some(TerminalTarget {
            cwd: meta.cwd.clone(),
            ..Default::default()
        }),
        source: Some("watcher".to_string()),
        remote_host: None,
        title_hint,
        title_priority,
        last_message,
        metadata_only: false,
        is_executor: false,
        timestamp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_dsh_v4_lifecycle() {
        let mut meta = DshSessionMeta::default();
        assert!(parse_dsh_v4_line(
            r#"{"type":"session","version":4,"id":"session-dsh-9","createdAt":1796262822000,"cwd":"D:\\Studio"}"#,
            &mut meta
        )
        .is_none());
        assert_eq!(meta.session_id, "session-dsh-9");
        assert_eq!(meta.cwd.as_deref(), Some(r"D:\Studio"));

        let t = parse_dsh_v4_line(
            r#"{"type":"session/title","seq":1,"time":1796262823000,"data":{"title":"跑集成测试"}}"#,
            &mut meta,
        )
        .unwrap();
        assert!(t.metadata_only);
        assert_eq!(t.title_hint.as_deref(), Some("跑集成测试"));

        let call = parse_dsh_v4_line(
            r#"{"type":"tool/call","seq":2,"time":1796262824000,"data":{"name":"pwsh"}}"#,
            &mut meta,
        )
        .unwrap();
        assert_eq!(call.mode, AgentMode::Hop);

        assert!(parse_dsh_v4_line(
            r#"{"type":"assistant/message","seq":3,"time":1796262825000,"data":{"message":{"role":"assistant","content":[{"type":"text","text":"测试全部通过"}]}}}"#,
            &mut meta
        )
        .is_none());

        let end = parse_dsh_v4_line(
            r#"{"type":"turn/end","seq":4,"time":1796262826000,"data":{"reason":{"kind":"completed"}}}"#,
            &mut meta,
        )
        .unwrap();
        assert_eq!(end.mode, AgentMode::Sleep);
        assert_eq!(end.last_message.as_deref(), Some("测试全部通过"));
    }
}
