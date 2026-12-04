use crate::adapters::{antigravity, claude, codex, deepseek, drift_report, HarnessDriftStatus};
use crate::model::{AgentMode, AttentionEvent};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelinePoint {
    pub at: DateTime<Utc>,
    pub mode: AgentMode,
    pub short: String,
    pub label: String,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub subagent_done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionReplay {
    pub harness: String,
    pub session_id: String,
    pub title: Option<String>,
    #[serde(skip)]
    pub title_priority: u8,
    pub last_message: Option<String>,
    pub final_mode: AgentMode,
    pub wait_count: usize,
    pub subagent_events: usize,
    #[serde(default)]
    pub is_executor: bool,
    pub timeline: Vec<TimelinePoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayReport {
    pub files_processed: usize,
    pub lines_processed: usize,
    pub events_emitted: usize,
    pub sessions: Vec<SessionReplay>,
    pub drift: Vec<HarnessDriftStatus>,
}

/// Detect harness type from a file path if `--harness` was not explicitly provided.
pub fn detect_harness_for_path(path: &Path) -> Option<&'static str> {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    if norm.contains("/.claude/") || norm.contains("/claude/") {
        return Some("claude");
    }
    if norm.contains("/.codex/") || norm.contains("/codex/") || name.starts_with("rollout-") {
        return Some("codex");
    }
    if norm.contains("/antigravity/") || name == "transcript.jsonl" {
        return Some("antigravity");
    }
    if norm.contains("/.dsh/")
        || norm.contains("/deepseek/")
        || name.ends_with(".zstd")
        || name.ends_with(".zst")
        || name.starts_with("session.v4.")
    {
        return Some("deepseek");
    }
    None
}

/// Replay a single historical session file or an entire directory tree through the real adapters,
/// returning per-session state timelines and drift statistics.
pub fn replay_path(target: &Path, explicit_harness: Option<&str>) -> Result<ReplayReport> {
    let mut files = Vec::new();
    if target.is_file() {
        files.push(target.to_path_buf());
    } else if target.is_dir() {
        collect_replay_files(target, explicit_harness, &mut files);
        files.sort();
    } else {
        anyhow::bail!("replay target does not exist: {}", target.display());
    }

    let mut report = ReplayReport {
        files_processed: 0,
        lines_processed: 0,
        events_emitted: 0,
        sessions: Vec::new(),
        drift: Vec::new(),
    };

    let mut by_session: BTreeMap<(String, String), SessionReplay> = BTreeMap::new();
    let codex_index_titles = codex::find_codex_root_for_path(target)
        .map(|root| codex::load_session_index_titles(&root))
        .unwrap_or_default();

    for file in files {
        let Some(harness) = explicit_harness
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| detect_harness_for_path(&file).map(ToString::to_string))
        else {
            continue;
        };

        let (lines_n, events) = parse_file_events_with_index(&file, &harness, &codex_index_titles)
            .with_context(|| format!("replay {}", file.display()))?;
        report.files_processed += 1;
        report.lines_processed += lines_n;

        for ev in events {
            report.events_emitted += 1;
            let key_sid = ev
                .parent_session_id
                .clone()
                .unwrap_or_else(|| ev.session_id.clone());
            let entry = by_session
                .entry((ev.harness.clone(), key_sid.clone()))
                .or_insert_with(|| SessionReplay {
                    harness: ev.harness.clone(),
                    session_id: key_sid,
                    title: None,
                    title_priority: 0,
                    last_message: None,
                    final_mode: ev.mode,
                    wait_count: 0,
                    subagent_events: 0,
                    is_executor: ev.is_executor,
                    timeline: Vec::new(),
                });
            if ev.is_executor && ev.parent_session_id.is_none() {
                entry.is_executor = true;
            }

            if let Some(t) = ev.title_hint.filter(|s| !s.is_empty()) {
                if ev.title_priority >= entry.title_priority
                    && (ev.title_priority > crate::model::TITLE_PRIORITY_FIRST_PROMPT
                        || entry.title.is_none())
                {
                    entry.title = Some(t);
                    entry.title_priority = ev.title_priority;
                }
            }
            if let Some(lm) = ev.last_message.filter(|s| !s.is_empty()) {
                entry.last_message = Some(lm);
            }
            if ev.metadata_only {
                continue;
            }
            if ev.parent_session_id.is_some() {
                entry.subagent_events += 1;
                // Subagent events MUST NOT alter parent final_mode!
                entry.timeline.push(TimelinePoint {
                    at: ev.timestamp,
                    mode: ev.mode,
                    short: ev.short.unwrap_or_default(),
                    label: ev.label.unwrap_or_default(),
                    parent_session_id: ev.parent_session_id,
                    subagent_done: ev.subagent_done,
                });
                continue;
            }
            entry.final_mode = ev.mode;
            if ev.mode == AgentMode::Wait {
                entry.wait_count += 1;
            }
            entry.timeline.push(TimelinePoint {
                at: ev.timestamp,
                mode: ev.mode,
                short: ev.short.unwrap_or_default(),
                label: ev.label.unwrap_or_default(),
                parent_session_id: None,
                subagent_done: false,
            });
        }
    }

    report.sessions = by_session.into_values().collect();
    report.drift = drift_report();
    Ok(report)
}

/// Parse all events from a single history file for a given harness.
pub fn parse_file_events(path: &Path, harness: &str) -> Result<(usize, Vec<AttentionEvent>)> {
    let empty = std::collections::HashMap::new();
    parse_file_events_with_index(path, harness, &empty)
}

pub fn parse_file_events_with_index(
    path: &Path,
    harness: &str,
    codex_index_titles: &std::collections::HashMap<String, String>,
) -> Result<(usize, Vec<AttentionEvent>)> {
    match harness {
        "claude" => {
            let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            let is_sub = norm.contains("/subagents/");
            let sub_stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string());
            let f = File::open(path)?;
            let reader = BufReader::new(f);
            let mut lines = 0usize;
            let mut events = Vec::new();
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                lines += 1;
                if let Some(ev) = claude::parse_transcript_line_with_context(
                    trimmed,
                    None,
                    is_sub,
                    sub_stem.as_deref(),
                ) {
                    events.push(ev);
                }
            }
            Ok((lines, events))
        }
        "codex" => {
            let f = File::open(path)?;
            let reader = BufReader::new(f);
            let mut lines = 0usize;
            let mut events = Vec::new();
            let mut meta: Option<codex::CodexSessionMeta> = None;
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                lines += 1;
                if let Some(m) = codex::parse_rollout_meta(trimmed) {
                    if !m.is_guardian && m.parent_thread_id.is_none() {
                        if let Some(title) = codex_index_titles.get(&m.session_id) {
                            events.push(codex::make_session_title_event(&m, title.clone()));
                        }
                    }
                    meta = Some(m);
                    continue;
                }
                if let Some(ref m) = meta {
                    if let Some(ev) = codex::parse_rollout_line(trimmed, m) {
                        events.push(ev);
                    }
                }
            }
            Ok((lines, events))
        }
        "antigravity" => {
            let conv_id = path
                .ancestors()
                .nth(3)
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    path.file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "antigravity".to_string())
                });
            let f = File::open(path)?;
            let reader = BufReader::new(f);
            let mut lines = 0usize;
            let mut events = Vec::new();
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                lines += 1;
                if let Some(ev) = antigravity::parse_transcript_line(&conv_id, trimmed, None) {
                    events.push(ev);
                }
            }
            Ok((lines, events))
        }
        "deepseek" | "dsh" => {
            let raw_lines = deepseek::read_dsh_lines(path)?;
            let lines = raw_lines.len();
            let mut meta = deepseek::DshSessionMeta::default();
            let mut events = Vec::new();
            for l in &raw_lines {
                if let Some(ev) = deepseek::parse_dsh_v4_line(l, &mut meta) {
                    events.push(ev);
                }
            }
            Ok((lines, events))
        }
        other => anyhow::bail!("unsupported replay harness: {}", other),
    }
}

/// Tail the last `tail_bytes` of a JSONL file cleanly (discarding any partial first line) for fast crash recovery.
pub fn read_tail_lines(path: &Path, tail_bytes: u64) -> Vec<String> {
    use std::io::{Seek, SeekFrom};
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    let len = meta.len();
    let start = len.saturating_sub(tail_bytes);
    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut reader = BufReader::new(f);
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    let mut skip_first = start > 0;
    while let Ok(n) = reader.read_until(b'\n', &mut buf) {
        if n == 0 {
            break;
        }
        if skip_first {
            skip_first = false;
            buf.clear();
            continue;
        }
        let s = String::from_utf8_lossy(&buf);
        let t = s.trim();
        if !t.is_empty() {
            lines.push(t.to_string());
        }
        buf.clear();
    }
    lines
}

fn collect_replay_files(dir: &Path, explicit_harness: Option<&str>, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_replay_files(&p, explicit_harness, out);
        } else if p.is_file() {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Skip Antigravity duplicate `transcript_full.jsonl` when `transcript.jsonl` is the canonical log
            if name == "transcript_full.jsonl" {
                continue;
            }
            let is_supported_ext =
                name.ends_with(".jsonl") || name.ends_with(".zstd") || name.ends_with(".zst");
            if is_supported_ext
                && (explicit_harness.is_some() || detect_harness_for_path(&p).is_some())
            {
                out.push(p);
            }
        }
    }
}
