use crate::adapters::{antigravity, claude, codex, deepseek};
use crate::model::AttentionEvent;
use crate::pid_watch::ProcessExitWatcher;
use crate::store::IslandStore;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::{debug, warn};

/// Event-driven filesystem watcher (Windows ReadDirectoryChangesW via `notify`).
/// Zero polling: only reacts when session files or inbox drop files actually change.
pub struct SessionWatcher {
    _watcher: RecommendedWatcher,
}

#[derive(Default)]
struct TailState {
    offsets: HashMap<PathBuf, u64>,
    codex_meta: HashMap<PathBuf, codex::CodexSessionMeta>,
    dsh_state: HashMap<PathBuf, (usize, deepseek::DshSessionMeta)>,
    agy_meta: HashMap<String, antigravity::AntigravityConvMeta>,
}

impl SessionWatcher {
    pub fn start(
        store: Arc<Mutex<IslandStore>>,
        tx: broadcast::Sender<crate::model::IslandSnapshot>,
        pid_watcher: Arc<ProcessExitWatcher>,
        island_home: PathBuf,
        user_home: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let inbox_dir = island_home.join("inbox");
        fs::create_dir_all(&inbox_dir)?;

        let tail = Arc::new(Mutex::new(TailState::default()));
        let store_cb = Arc::clone(&store);
        let tx_cb = tx.clone();
        let pid_cb = Arc::clone(&pid_watcher);
        let inbox_cb = inbox_dir.clone();
        let user_home_cb = user_home.clone();
        let tail_cb = Arc::clone(&tail);

        let mut watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            let Ok(event) = res else {
                return;
            };
            if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_)) {
                return;
            }
            for path in event.paths {
                handle_changed_path(
                    &path,
                    &inbox_cb,
                    user_home_cb.as_deref(),
                    &store_cb,
                    &tx_cb,
                    &pid_cb,
                    &tail_cb,
                );
            }
        })?;

        // Watch inbox drop directory (non-recursive)
        watcher.watch(&inbox_dir, RecursiveMode::NonRecursive)?;

        // Watch all 4 local harness transcript roots (strictly read-only!)
        if let Some(home) = user_home {
            for (rel, mode) in [
                (".claude/projects", RecursiveMode::Recursive),
                (".codex/sessions", RecursiveMode::Recursive),
                (".dsh/sessions", RecursiveMode::Recursive),
                (".gemini/antigravity/brain", RecursiveMode::Recursive),
            ] {
                let p = home.join(rel);
                if p.exists() {
                    if let Err(e) = watcher.watch(&p, mode) {
                        warn!("could not watch {}: {}", p.display(), e);
                    } else {
                        debug!("watching {}", p.display());
                    }
                }
            }
        }

        Ok(Self { _watcher: watcher })
    }
}

fn handle_changed_path(
    path: &Path,
    inbox_dir: &Path,
    user_home: Option<&Path>,
    store: &Arc<Mutex<IslandStore>>,
    tx: &broadcast::Sender<crate::model::IslandSnapshot>,
    pid_watcher: &Arc<ProcessExitWatcher>,
    tail: &Arc<Mutex<TailState>>,
) {
    if !path.is_file() {
        return;
    }

    // 1. Inbox drop file: <island_home>/inbox/*.json
    if path.starts_with(inbox_dir) && path.extension().and_then(|e| e.to_str()) == Some("json") {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim_start_matches('\u{FEFF}').trim();
            if !trimmed.is_empty() {
                if let Ok(ev) = serde_json::from_str::<AttentionEvent>(trimmed) {
                    emit_if_changed(store, tx, pid_watcher, vec![ev]);
                    let _ = fs::remove_file(path);
                } else if let Ok(meta) = fs::metadata(path) {
                    if let Ok(modified) = meta.modified() {
                        if modified.elapsed().map(|d| d.as_secs() > 5).unwrap_or(false) {
                            let _ = fs::remove_file(path);
                        }
                    }
                }
            }
        }
        return;
    }

    let path_str = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_jsonl = ext == "jsonl";

    // 2. Claude Code session transcript (both main and */subagents/agent-*.jsonl)
    if is_jsonl && path_str.contains("/.claude/projects/") {
        let is_subagent = path_str.contains("/subagents/");
        let sub_stem = path.file_stem().map(|s| s.to_string_lossy().to_string());
        let lines = read_new_lines(path, tail);
        let events: Vec<AttentionEvent> = lines
            .iter()
            .filter_map(|l| {
                claude::parse_transcript_line_with_context(l, None, is_subagent, sub_stem.as_deref())
            })
            .collect();
        emit_if_changed(store, tx, pid_watcher, events);
        return;
    }

    // 3. Codex rollout transcript
    if is_jsonl && path_str.contains("/.codex/sessions/") {
        let (meta, is_first_meta) = {
            let mut st = tail.lock().unwrap();
            if let Some(m) = st.codex_meta.get(path).cloned() {
                (Some(m), false)
            } else if let Some(m) = read_codex_header_meta(path) {
                st.codex_meta.insert(path.to_path_buf(), m.clone());
                (Some(m), true)
            } else {
                (None, false)
            }
        };
        if let Some(meta) = meta {
            if is_first_meta {
                let mut guard = store.lock().unwrap();
                if guard.note_codex_meta(meta.clone()) {
                    let _ = tx.send(guard.snapshot(chrono::Utc::now(), true));
                }
            }
            if meta.is_guardian {
                return; // Completely ignore guardian review subthreads!
            }
            let lines = read_new_lines(path, tail);
            let mut events: Vec<AttentionEvent> = Vec::new();
            if is_first_meta && meta.parent_thread_id.is_none() {
                if let Some(root) = codex::find_codex_root_for_path(path) {
                    let titles = codex::load_session_index_titles(&root);
                    if let Some(t) = titles.get(&meta.session_id) {
                        events.push(codex::make_session_title_event(&meta, t.clone()));
                    }
                }
            }
            for l in &lines {
                if let Some(ev) = codex::parse_rollout_line(l, &meta) {
                    events.push(ev);
                }
            }
            emit_if_changed(store, tx, pid_watcher, events);
        }
        return;
    }

    // 4. DeepSeek Harness session records (`session.v4.jsonl.zstd` or `.jsonl`)
    if path_str.contains("/.dsh/sessions/") && (ext == "zstd" || ext == "zst" || is_jsonl) {
        if let Ok(all_lines) = deepseek::read_dsh_lines(path) {
            let events = {
                let mut st = tail.lock().unwrap();
                let (seen_count, meta) = st
                    .dsh_state
                    .entry(path.to_path_buf())
                    .or_insert_with(|| (0, deepseek::DshSessionMeta::default()));
                if *seen_count > all_lines.len() {
                    *seen_count = 0;
                }
                let mut out = Vec::new();
                for line in &all_lines[*seen_count..] {
                    if let Some(ev) = deepseek::parse_dsh_v4_line(line, meta) {
                        out.push(ev);
                    }
                }
                *seen_count = all_lines.len();
                out
            };
            emit_if_changed(store, tx, pid_watcher, events);
        }
        return;
    }

    // 5. Antigravity transcript (`~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl`)
    if is_jsonl
        && path_str.ends_with("/transcript.jsonl")
        && path_str.contains("/antigravity/brain/")
    {
        let conv_id = path
            .ancestors()
            .nth(3)
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "agy".to_string());

        let meta = {
            let mut st = tail.lock().unwrap();
            if let Some(m) = st.agy_meta.get(&conv_id).cloned() {
                m
            } else {
                let fetched = user_home
                    .and_then(|uh| antigravity::fetch_conversation_meta(uh, &conv_id))
                    .unwrap_or_default();
                st.agy_meta.insert(conv_id.clone(), fetched.clone());
                fetched
            }
        };

        let lines = read_new_lines(path, tail);
        let events: Vec<AttentionEvent> = lines
            .iter()
            .filter_map(|l| antigravity::parse_transcript_line_with_meta(&conv_id, l, &meta))
            .collect();
        emit_if_changed(store, tx, pid_watcher, events);
    }
}

fn read_codex_header_meta(path: &Path) -> Option<codex::CodexSessionMeta> {
    let f = File::open(path).ok()?;
    let reader = BufReader::new(f);
    for line in reader.lines().take(5).flatten() {
        if let Some(m) = codex::parse_rollout_meta(&line) {
            return Some(m);
        }
    }
    None
}

fn read_new_lines(path: &Path, tail: &Arc<Mutex<TailState>>) -> Vec<String> {
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    let file_len = meta.len();
    let (start_offset, discard_first_partial) = {
        let mut st = tail.lock().unwrap();
        let is_new = !st.offsets.contains_key(path);
        let entry = st.offsets.entry(path.to_path_buf()).or_insert_with(|| {
            // On first touch of an already-large file, start near the end (last 16KB) to stay lightweight
            file_len.saturating_sub(16 * 1024)
        });
        if *entry > file_len {
            *entry = 0; // file truncated/rotated
        }
        (*entry, is_new && *entry > 0)
    };

    let Ok(mut f) = File::open(path) else {
        return Vec::new();
    };
    if f.seek(SeekFrom::Start(start_offset)).is_err() {
        return Vec::new();
    }

    // Read raw bytes until '\n' so seeking mid-UTF-8-scalar on Chinese/Unicode transcripts NEVER stalls!
    let mut reader = BufReader::new(f);
    let mut lines = Vec::new();
    let mut new_offset = start_offset;
    let mut buf: Vec<u8> = Vec::new();
    let mut skip_first = discard_first_partial;
    while let Ok(n) = reader.read_until(b'\n', &mut buf) {
        if n == 0 {
            break;
        }
        if buf.ends_with(b"\n") {
            new_offset += n as u64;
            if skip_first {
                skip_first = false;
                buf.clear();
                continue;
            }
            let text = String::from_utf8_lossy(&buf);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
            }
            buf.clear();
        } else {
            // Partial line still being flushed; retry on next modify event
            break;
        }
    }

    if new_offset != start_offset {
        let mut st = tail.lock().unwrap();
        st.offsets.insert(path.to_path_buf(), new_offset);
    }
    lines
}

fn emit_if_changed(
    store: &Arc<Mutex<IslandStore>>,
    tx: &broadcast::Sender<crate::model::IslandSnapshot>,
    pid_watcher: &Arc<ProcessExitWatcher>,
    events: Vec<AttentionEvent>,
) {
    if events.is_empty() {
        return;
    }
    let mut pids = Vec::new();
    for ev in &events {
        if ev.remote_host.is_none() {
            if let Some(pid) = ev.terminal.as_ref().and_then(|t| t.pid) {
                pids.push(pid);
            }
        }
    }
    let mut guard = store.lock().unwrap();
    let mut any = false;
    for ev in events {
        if guard.apply_event(ev) {
            any = true;
        }
    }
    let snap = if any {
        Some(guard.snapshot(chrono::Utc::now(), true))
    } else {
        None
    };
    drop(guard);

    for pid in pids {
        pid_watcher.watch_pid(pid);
    }
    if let Some(snap) = snap {
        let _ = tx.send(snap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn read_new_lines_handles_large_utf8_cjk_files_without_stalling() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("big_cjk.jsonl");
        let mut f = File::create(&file_path).unwrap();
        for i in 0..400 {
            writeln!(f, "{{\"idx\":{},\"text\":\"中文测试内容确保多字节字符不会被截断卡死\"}}", i).unwrap();
        }
        f.flush().unwrap();

        let tail = Arc::new(Mutex::new(TailState::default()));
        let first = read_new_lines(&file_path, &tail);
        assert!(!first.is_empty(), "should decode lines after discarding initial partial line");
        assert!(first.last().unwrap().contains("\"idx\":399"));

        let mut f2 = fs::OpenOptions::new().append(true).open(&file_path).unwrap();
        writeln!(f2, "{{\"idx\":400,\"text\":\"新增一行中文\"}}").unwrap();
        f2.flush().unwrap();

        let second = read_new_lines(&file_path, &tail);
        assert_eq!(second.len(), 1);
        assert!(second[0].contains("新增一行中文"));
    }
}
