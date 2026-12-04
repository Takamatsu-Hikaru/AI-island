use chrono::Utc;
use island_core::adapters::codex;
use island_core::model::{AgentMode, AttentionEvent, BindSessionRequest, RegisterProjectRequest};
use island_core::store::IslandStore;
use tempfile::tempdir;

#[test]
fn v021_s1_codex_exec_hidden_unless_parented_or_explicitly_bound() {
    let home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let sub_dir = proj_dir.path().join("render-jobs");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();
    let sub_path = sub_dir.to_string_lossy().to_string();

    let mut store = IslandStore::load(home.path().to_path_buf(), 19901).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj_path.clone(),
            name: Some("JaegerHarness".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("claude".to_string()),
        })
        .unwrap();

    // 1. Unbound, unparented codex_exec rollout -> MUST NOT appear as a top-level agent!
    let exec_meta_line = serde_json::json!({
        "timestamp": Utc::now().to_rfc3339(),
        "type": "session_meta",
        "payload": {
            "id": "exec-unparented-01",
            "cwd": sub_path,
            "originator": "codex_exec",
            "source": "exec"
        }
    })
    .to_string();
    let meta1 = codex::parse_rollout_meta(&exec_meta_line).unwrap();
    assert!(meta1.is_exec);
    let exec_tool_line = serde_json::json!({
        "timestamp": Utc::now().to_rfc3339(),
        "type": "response_item",
        "payload": { "type": "function_call", "name": "exec_command", "arguments": "{\"cmd\":\"ls\"}" }
    })
    .to_string();
    let ev1 = codex::parse_rollout_line(&exec_tool_line, &meta1).unwrap();
    assert!(ev1.is_executor);
    store.apply_event(ev1);

    let snap = store.snapshot(Utc::now(), true);
    assert!(
        snap.projects[0].agents.is_empty(),
        "unbound unparented codex_exec must be hidden, got {:?}",
        snap.projects[0].agents
    );

    // 2. Parent Claude session + codex notify carrying CLAUDE_CODE_SESSION_ID -> attaches as subagent
    //    AND subsequent watcher events for that exec session reuse persisted parent relation even after restart!
    store.apply_event(AttentionEvent {
        session_id: "claude-parent-01".to_string(),
        project_id: None,
        cwd: Some(proj_path.clone()),
        harness: "claude".to_string(),
        mode: AgentMode::Hop,
        short: Some("编排任务".to_string()),
        label: Some("编排任务".to_string()),
        traj_text: None,
        parent_session_id: None,
        subagent_done: false,
        terminal: None,
        source: Some("hook".to_string()),
        remote_host: None,
        title_hint: Some("主对话".to_string()),
        title_priority: 40,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    });

    // Notify hook with inherited parent session id (e.g. approval-requested -> Wait while running)
    let notify_json = serde_json::json!({
        "type": "approval-requested",
        "thread-id": "exec-parented-02",
        "cwd": sub_path,
        "last-assistant-message": "Running build verification"
    })
    .to_string();
    let notify_ev = codex::parse_notify_payload_with_parent(
        &notify_json,
        None,
        Some("claude-parent-01".to_string()),
    )
    .unwrap();
    assert!(notify_ev.is_executor);
    assert_eq!(notify_ev.parent_session_id.as_deref(), Some("claude-parent-01"));
    assert!(store.apply_event(notify_ev));

    let snap2 = store.snapshot(Utc::now(), true);
    assert_eq!(snap2.projects[0].agents.len(), 1, "only parent claude should be top-level");
    assert_eq!(snap2.projects[0].agents[0].id, "claude-parent-01");
    assert_eq!(snap2.projects[0].agents[0].subs.len(), 1);
    assert_eq!(snap2.projects[0].agents[0].subs[0].id, "exec-parented-02");

    // Reload store -> persisted exec_parents MUST still route watcher events of exec-parented-02 under claude-parent-01!
    let mut store2 = IslandStore::load(home.path().to_path_buf(), 19901).unwrap();
    store2.apply_event(AttentionEvent {
        session_id: "claude-parent-01".to_string(),
        project_id: None,
        cwd: Some(proj_path.clone()),
        harness: "claude".to_string(),
        mode: AgentMode::Hop,
        short: Some("编排任务".to_string()),
        label: Some("编排任务".to_string()),
        traj_text: None,
        parent_session_id: None,
        subagent_done: false,
        terminal: None,
        source: Some("hook".to_string()),
        remote_host: None,
        title_hint: Some("主对话".to_string()),
        title_priority: 40,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    });
    let meta2_line = serde_json::json!({
        "timestamp": Utc::now().to_rfc3339(),
        "type": "session_meta",
        "payload": {
            "id": "exec-parented-02",
            "cwd": sub_path,
            "originator": "codex_exec",
            "source": "exec"
        }
    })
    .to_string();
    let meta2 = codex::parse_rollout_meta(&meta2_line).unwrap();
    let ev2_work = codex::parse_rollout_line(&exec_tool_line, &meta2).unwrap();
    assert!(store2.apply_event(ev2_work));
    let snap3 = store2.snapshot(Utc::now(), true);
    assert_eq!(snap3.projects[0].agents.len(), 1);
    assert_eq!(snap3.projects[0].agents[0].subs.len(), 1);
    assert_eq!(snap3.projects[0].agents[0].subs[0].id, "exec-parented-02");

    // When exec finishes (task_complete -> Sleep), child row cleanly clears!
    let done_line = serde_json::json!({
        "timestamp": Utc::now().to_rfc3339(),
        "type": "event_msg",
        "payload": { "type": "task_complete", "last_agent_message": "done" }
    })
    .to_string();
    let ev2_done = codex::parse_rollout_line(&done_line, &meta2).unwrap();
    store2.apply_event(ev2_done);
    let snap4 = store2.snapshot(Utc::now(), true);
    assert_eq!(snap4.projects[0].agents[0].subs.len(), 0, "completed exec subagent must clear");

    // 3. Explicitly bound codex_exec session MUST appear normally as a top-level agent!
    store2
        .bind_session(BindSessionRequest {
            project: "jaegerharness".to_string(),
            session_id: "exec-bound-03".to_string(),
            harness: "codex".to_string(),
            title: Some("手动绑定的 exec 任务".to_string()),
        })
        .unwrap();
    let meta3_line = serde_json::json!({
        "timestamp": Utc::now().to_rfc3339(),
        "type": "session_meta",
        "payload": {
            "id": "exec-bound-03",
            "cwd": sub_path,
            "originator": "codex_exec",
            "source": "exec"
        }
    })
    .to_string();
    let meta3 = codex::parse_rollout_meta(&meta3_line).unwrap();
    let ev3 = codex::parse_rollout_line(&exec_tool_line, &meta3).unwrap();
    assert!(store2.apply_event(ev3));
    let snap5 = store2.snapshot(Utc::now(), true);
    assert!(
        snap5.projects[0].agents.iter().any(|a| a.id == "exec-bound-03"),
        "explicitly bound codex_exec MUST appear as a top-level agent"
    );
}

#[test]
fn v021_s2_codex_titles_use_session_index_and_skip_injected_blocks() {
    let dir = tempdir().unwrap();
    let codex_root = dir.path().join(".codex");
    let day_dir = codex_root.join("sessions").join("2026").join("12").join("04");
    std::fs::create_dir_all(&day_dir).unwrap();

    // Write session_index.jsonl with a real thread_name AND a Guardian review entry (which must be skipped)
    let index_content = [
        serde_json::json!({"id": "sess-indexed", "thread_name": "重构渲染管线并验证帧率", "updated_at": "2026-12-04T06:00:00Z"}).to_string(),
        serde_json::json!({"id": "sess-guardian", "thread_name": "Guardian review", "updated_at": "2026-12-04T06:01:00Z"}).to_string(),
    ]
    .join("\n");
    std::fs::write(codex_root.join("session_index.jsonl"), index_content).unwrap();

    let titles = codex::load_session_index_titles(&codex_root);
    assert_eq!(
        titles.get("sess-indexed").map(String::as_str),
        Some("重构渲染管线并验证帧率")
    );
    assert!(
        !titles.contains_key("sess-guardian"),
        "Guardian review must not be loaded from session_index.jsonl"
    );

    // 1. Exec session with injected # AGENTS.md + <environment_context> + <image> + real multi-line prompt
    let exec_rollout = day_dir.join("rollout-2026-12-04T06-00-00-sess-exec.jsonl");
    let lines = [
        serde_json::json!({
            "timestamp": "2026-12-04T06:00:00Z",
            "type": "session_meta",
            "payload": { "id": "sess-exec", "cwd": "D:\\Work\\Demo", "originator": "codex_exec", "source": "exec" }
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-12-04T06:00:01Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nAlways run tests.\n</INSTRUCTIONS>" },
                    { "type": "input_text", "text": "<environment_context>\n  <cwd>D:\\Work\\Demo</cwd>\n</environment_context>" },
                    { "type": "input_text", "text": "<user_instructions>\nDo not break API.\n</user_instructions>" },
                    { "type": "input_text", "text": "<image name=[Image #1] path=\"D:\\Work\\img.png\">" },
                    { "type": "input_text", "text": "</image>" },
                    { "type": "input_text", "text": "Fix camera rig jitter in scene 3\nDetailed step 2 follows here." }
                ]
            }
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-12-04T06:00:05Z",
            "type": "event_msg",
            "payload": { "type": "task_complete", "last_agent_message": "Done fixing rig." }
        })
        .to_string(),
    ]
    .join("\n");
    std::fs::write(&exec_rollout, lines).unwrap();

    // 2. Indexed interactive session: thread_name from session_index.jsonl MUST beat first user prompt!
    let indexed_rollout = day_dir.join("rollout-2026-12-04T06-02-00-sess-indexed.jsonl");
    let lines2 = [
        serde_json::json!({
            "timestamp": "2026-12-04T06:02:00Z",
            "type": "session_meta",
            "payload": { "id": "sess-indexed", "cwd": "D:\\Work\\Demo", "originator": "codex_work_desktop", "source": "cli" }
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-12-04T06:02:01Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "# AGENTS.md instructions for repo" },
                    { "type": "input_text", "text": "Some raw first prompt text" }
                ]
            }
        })
        .to_string(),
        serde_json::json!({
            "timestamp": "2026-12-04T06:02:05Z",
            "type": "event_msg",
            "payload": { "type": "task_complete", "last_agent_message": "Finished pipeline refactor." }
        })
        .to_string(),
    ]
    .join("\n");
    std::fs::write(&indexed_rollout, lines2).unwrap();

    let rep = island_core::replay::replay_path(&day_dir, Some("codex")).unwrap();
    let exec_s = rep.sessions.iter().find(|s| s.session_id == "sess-exec").unwrap();
    let idx_s = rep.sessions.iter().find(|s| s.session_id == "sess-indexed").unwrap();

    assert!(exec_s.is_executor);
    assert_eq!(exec_s.title.as_deref(), Some("Fix camera rig jitter in scene 3"));
    assert!(!idx_s.is_executor);
    assert_eq!(idx_s.title.as_deref(), Some("重构渲染管线并验证帧率"));
}

#[test]
fn v021_s3_done_events_keep_status_phrase_in_short_and_last_message_separate() {
    // Codex notify: short MUST be status phrase ("本轮完成"), NOT truncated "Reviewed 1…"!
    let notify = r#"{
        "type": "agent-turn-complete",
        "thread-id": "thr-done-1",
        "cwd": "D:\\Work\\Demo",
        "last-assistant-message": "Reviewed 12 files and fixed both ring buffer edge cases."
    }"#;
    let ev = codex::parse_notify_payload_with_parent(notify, None, None).unwrap();
    assert_eq!(ev.mode, AgentMode::Sleep);
    assert_eq!(ev.short.as_deref(), Some("本轮完成"));
    assert!(
        !ev.short.as_deref().unwrap_or("").contains("Reviewed"),
        "short must never contain truncated last_message"
    );
    assert_eq!(
        ev.last_message.as_deref(),
        Some("Reviewed 12 files and fixed both ring buffer edge cases.")
    );

    // Claude Stop hook: short MUST be status phrase ("这一轮做完了"), NOT truncated last_message!
    let stop = r#"{
        "session_id": "cl-done-1",
        "cwd": "D:\\Work\\Demo",
        "hook_event_name": "Stop",
        "last_assistant_message": "Both ring buffers are now lock-free and verified."
    }"#;
    let ev_cl = island_core::adapters::claude::parse_hook_payload(None, stop, None).unwrap();
    assert_eq!(ev_cl.mode, AgentMode::Sleep);
    assert_eq!(ev_cl.short.as_deref(), Some("这一轮做完了"));
    assert_eq!(
        ev_cl.last_message.as_deref(),
        Some("Both ring buffers are now lock-free and verified.")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v021_s4_fast_cold_start_no_events_jsonl_replay_and_2h_done_cutoff() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();

    // Register project and poison events.jsonl with a legacy broken label
    {
        let mut store = IslandStore::load(home.path().to_path_buf(), 19904).unwrap();
        store
            .register_project(RegisterProjectRequest {
                path: proj_path.clone(),
                name: Some("FastStart".to_string()),
                desc: None,
                color: Some("#64D2FF".to_string()),
                harness: Some("claude".to_string()),
            })
            .unwrap();
    }
    let poisoned_ev = AttentionEvent {
        session_id: "legacy-poisoned".to_string(),
        project_id: None,
        cwd: Some(proj_path.clone()),
        harness: "claude".to_string(),
        mode: AgentMode::Hop,
        short: Some("OLD_BUGGY_LABEL".to_string()),
        label: Some("OLD_BUGGY_LABEL".to_string()),
        traj_text: None,
        parent_session_id: None,
        subagent_done: false,
        terminal: None,
        source: Some("hook".to_string()),
        remote_host: None,
        title_hint: None,
        title_priority: 0,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    };
    std::fs::write(
        home.path().join("events.jsonl"),
        format!("{}\n", serde_json::to_string(&poisoned_ev).unwrap()),
    )
    .unwrap();

    // Native Claude transcripts:
    // (a) Wait 30m ago -> MUST recover
    // (b) Sleep 45m ago (<2h) -> MUST recover
    // (c) Sleep 5h ago (>2h) -> MUST NOT recover
    let claude_dir = user_home.path().join(".claude").join("projects").join("faststart");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let now = Utc::now();
    let t_30m = (now - chrono::Duration::minutes(30)).to_rfc3339();
    let t_45m = (now - chrono::Duration::minutes(45)).to_rfc3339();
    let t_5h = (now - chrono::Duration::hours(5)).to_rfc3339();

    std::fs::write(
        claude_dir.join("wait-recent.jsonl"),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "wait-recent",
            "cwd": proj_path,
            "timestamp": t_30m,
            "message": { "role": "assistant", "content": [{ "type": "tool_use", "name": "AskUserQuestion", "input": { "questions": [{ "question": "Proceed?" }] } }] }
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("done-recent.jsonl"),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "done-recent",
            "cwd": proj_path,
            "timestamp": t_45m,
            "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "Finished 45m ago." }] }
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    std::fs::write(
        claude_dir.join("done-old.jsonl"),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "done-old",
            "cwd": proj_path,
            "timestamp": t_5h,
            "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "Finished 5h ago." }] }
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    let daemon = island_core::server::start_daemon(
        home.path().to_path_buf(),
        0,
        Some(user_home.path().to_path_buf()),
    )
    .await
    .unwrap();
    daemon.wait_for_recovery().await;

    let snap = daemon.handle.snapshot();
    let ids: Vec<&str> = snap.projects[0].agents.iter().map(|a| a.id.as_str()).collect();
    assert!(!ids.contains(&"legacy-poisoned"), "events.jsonl MUST NOT be replayed on boot");
    assert!(ids.contains(&"wait-recent"), "recent Wait session must recover");
    assert!(ids.contains(&"done-recent"), "<2h Sleep session must recover");
    assert!(!ids.contains(&"done-old"), ">2h Sleep session must NOT recover: {:?}", ids);

    // Measure cold-start `/health` latency against REAL user dataset (read-only! temp island_home + port 0)
    if let Some(real_home) = dirs::home_dir() {
        let cold_home = tempdir().unwrap();
        let t0 = std::time::Instant::now();
        let d_real = island_core::server::start_daemon(
            cold_home.path().to_path_buf(),
            0,
            Some(real_home),
        )
        .await
        .unwrap();
        let port = d_real.handle.port;
        let health: serde_json::Value =
            island_core::http_client::get_json_fast(port, "/health", 1000).unwrap();
        let health_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(health["ok"], true);
        d_real.wait_for_recovery().await;
        let total_rec_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[COLD START REAL DATASET] /health={:.2}ms | full_bg_recovery={:.2}ms",
            health_ms, total_rec_ms
        );
        assert!(
            health_ms < 1000.0,
            "/health took {:.2}ms on real dataset (target < 1000ms)!",
            health_ms
        );
    }
}

#[test]
fn v021_s5_claude_subagent_handback_and_stale_recovery_do_not_linger() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();

    let mut store = IslandStore::load(home.path().to_path_buf(), 19905).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj_path.clone(),
            name: Some("SubCheck".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("claude".to_string()),
        })
        .unwrap();

    let claude_proj = user_home.path().join(".claude").join("projects").join("subcheck");
    let sub_dir = claude_proj.join("parent-01").join("subagents");
    std::fs::create_dir_all(&sub_dir).unwrap();

    let now = Utc::now();
    let t_now = (now - chrono::Duration::seconds(5)).to_rfc3339();
    let t_sub_active = (now - chrono::Duration::seconds(10)).to_rfc3339();
    let t_sub_stale = (now - chrono::Duration::minutes(25)).to_rfc3339();

    // Parent session active right now
    std::fs::write(
        claude_proj.join("parent-01.jsonl"),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "parent-01",
            "cwd": proj_path,
            "timestamp": t_now,
            "message": { "role": "assistant", "content": [{ "type": "tool_use", "name": "Bash", "input": { "command": "cargo test" } }] }
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    // Subagent 1: finished via SubagentHandback + trailing user tool_result -> MUST NOT linger!
    let sub1 = [
        serde_json::json!({
            "type": "assistant",
            "isSidechain": true,
            "agentId": "agent-handback",
            "sessionId": "parent-01",
            "cwd": proj_path,
            "timestamp": t_sub_active,
            "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "name": "Bash", "input": { "command": "rg foo" } }] }
        })
        .to_string(),
        serde_json::json!({
            "type": "assistant",
            "isSidechain": true,
            "agentId": "agent-handback",
            "sessionId": "parent-01",
            "cwd": proj_path,
            "timestamp": t_now,
            "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "name": "SubagentHandback", "input": { "result": "ok" } }] }
        })
        .to_string(),
        serde_json::json!({
            "type": "user",
            "isSidechain": true,
            "agentId": "agent-handback",
            "sessionId": "parent-01",
            "cwd": proj_path,
            "timestamp": t_now,
            "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "handed back" }] }
        })
        .to_string(),
    ]
    .join("\n");
    std::fs::write(sub_dir.join("agent-handback.jsonl"), sub1 + "\n").unwrap();

    // Subagent 2: abandoned 25m before parent's latest event -> MUST be pruned on recovery!
    std::fs::write(
        sub_dir.join("agent-abandoned.jsonl"),
        serde_json::json!({
            "type": "assistant",
            "isSidechain": true,
            "agentId": "agent-abandoned",
            "sessionId": "parent-01",
            "cwd": proj_path,
            "timestamp": t_sub_stale,
            "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "name": "WebFetch", "input": { "url": "https://example.com" } }] }
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    // Subagent 3: genuinely still running right now (10s ago) -> MUST remain visible!
    std::fs::write(
        sub_dir.join("agent-live.jsonl"),
        serde_json::json!({
            "type": "assistant",
            "isSidechain": true,
            "agentId": "agent-live",
            "sessionId": "parent-01",
            "cwd": proj_path,
            "timestamp": t_sub_active,
            "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "name": "Grep", "input": { "pattern": "fn main" } }] }
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    store.recover_from_harness_files(user_home.path());
    let snap = store.snapshot(now, true);
    assert_eq!(snap.projects[0].agents.len(), 1);
    let subs = &snap.projects[0].agents[0].subs;
    assert_eq!(subs.len(), 1, "only the genuinely live subagent should remain, got {:?}", subs);
    assert_eq!(subs[0].id, "agent-live");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v021_s6_bind_hydrates_unpooled_finished_sessions_for_all_4_harnesses() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();

    // Finished native session files from 30 minutes ago (recent enough to show as "可以收了").
    let old_ts = (Utc::now() - chrono::Duration::minutes(30)).to_rfc3339();

    // 1. Antigravity
    let agy_logs = user_home
        .path()
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join("agy-finished-01")
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&agy_logs).unwrap();
    let agy_lines = [
        serde_json::json!({ "type": "USER_INPUT", "status": "DONE", "created_at": old_ts, "content": "实现灵动岛 v0.2.1 绑定回填" }).to_string(),
        serde_json::json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": old_ts, "content": "已完成原生文件回填并通过测试。" }).to_string(),
    ]
    .join("\n");
    std::fs::write(agy_logs.join("transcript.jsonl"), agy_lines + "\n").unwrap();

    // 2. Claude
    let cl_dir = user_home.path().join(".claude").join("projects").join("other-dir");
    std::fs::create_dir_all(&cl_dir).unwrap();
    let cl_lines = [
        serde_json::json!({ "type": "custom-title", "sessionId": "cl-finished-02", "customTitle": "Claude 历史会话标题" }).to_string(),
        serde_json::json!({
            "type": "assistant",
            "sessionId": "cl-finished-02",
            "cwd": "D:\\Unregistered\\Other",
            "timestamp": old_ts,
            "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "Claude 历史会话已收尾。" }] }
        })
        .to_string(),
    ]
    .join("\n");
    std::fs::write(cl_dir.join("cl-finished-02.jsonl"), cl_lines + "\n").unwrap();

    // 3. Codex
    let codex_root = user_home.path().join(".codex");
    let codex_day = codex_root.join("sessions").join("2026").join("12").join("03");
    std::fs::create_dir_all(&codex_day).unwrap();
    std::fs::write(
        codex_root.join("session_index.jsonl"),
        serde_json::json!({ "id": "cx-finished-03", "thread_name": "Codex 索引标题" }).to_string() + "\n",
    )
    .unwrap();
    let cx_lines = [
        serde_json::json!({
            "timestamp": old_ts,
            "type": "session_meta",
            "payload": { "id": "cx-finished-03", "cwd": "D:\\Unregistered\\Codex", "originator": "codex_cli_rs", "source": "cli" }
        })
        .to_string(),
        serde_json::json!({
            "timestamp": old_ts,
            "type": "event_msg",
            "payload": { "type": "task_complete", "last_agent_message": "Codex 历史会话完成。" }
        })
        .to_string(),
    ]
    .join("\n");
    std::fs::write(
        codex_day.join("rollout-2026-12-03T10-00-00-cx-finished-03.jsonl"),
        cx_lines + "\n",
    )
    .unwrap();

    // 4. DeepSeek Harness (.jsonl v4)
    let dsh_dir = user_home.path().join(".dsh").join("sessions").join("dsh-finished-04");
    std::fs::create_dir_all(&dsh_dir).unwrap();
    let old_ms = (Utc::now() - chrono::Duration::minutes(30)).timestamp_millis();
    let dsh_lines = [
        serde_json::json!({ "type": "session", "id": "dsh-finished-04", "cwd": "D:\\Unregistered\\DSH", "time": old_ms }).to_string(),
        serde_json::json!({ "type": "session/title", "time": old_ms, "data": { "title": "DeepSeek 历史标题" } }).to_string(),
        serde_json::json!({ "type": "assistant/message", "time": old_ms, "data": { "message": { "content": "DeepSeek 已完成分析。" } } }).to_string(),
        serde_json::json!({ "type": "turn/end", "time": old_ms, "data": { "reason": "completed" } }).to_string(),
    ]
    .join("\n");
    std::fs::write(dsh_dir.join("session.v4.jsonl"), dsh_lines + "\n").unwrap();

    // Start daemon (none of these 4 sessions are in the unbound pool or recovered because they are >2h old Sleep / unregistered cwd!)
    let daemon = island_core::server::start_daemon(
        home.path().to_path_buf(),
        0,
        Some(user_home.path().to_path_buf()),
    )
    .await
    .unwrap();
    daemon.wait_for_recovery().await;
    let port = daemon.handle.port;

    // Register project
    island_core::http_client::post_json_fast_with_home(
        home.path(),
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: proj_path.clone(),
            name: Some("AgentIsland".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("antigravity".to_string()),
        },
        500,
    )
    .unwrap();

    // Bind all 4 unpooled sessions via HTTP POST /v1/bind -> each MUST hydrate immediately!
    for (sid, harness) in [
        ("agy-finished-01", "antigravity"),
        ("cl-finished-02", "claude"),
        ("cx-finished-03", "codex"),
        ("dsh-finished-04", "deepseek"),
    ] {
        let resp_raw = island_core::http_client::post_json_fast_with_home(
            home.path(),
            port,
            "/v1/bind",
            &BindSessionRequest {
                project: "agentisland".to_string(),
                session_id: sid.to_string(),
                harness: harness.to_string(),
                title: None,
            },
            1000,
        )
        .unwrap();
        let resp: serde_json::Value = serde_json::from_str(&resp_raw).unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(
            resp["promoted"], true,
            "binding unpooled {} session {} must hydrate and set promoted=true",
            harness, sid
        );
    }

    let snap = daemon.handle.snapshot();
    let agents = &snap.projects[0].agents;
    assert_eq!(agents.len(), 4, "all 4 bound unpooled sessions must display on the island");

    let agy = agents.iter().find(|a| a.id == "agy-finished-01").unwrap();
    assert_eq!(agy.mode, AgentMode::Sleep);
    assert_eq!(agy.title.as_deref(), Some("实现灵动岛 v0.2.1 绑定回填"));
    assert_eq!(agy.last_message.as_deref(), Some("已完成原生文件回填并通过测试。"));

    let cl = agents.iter().find(|a| a.id == "cl-finished-02").unwrap();
    assert_eq!(cl.mode, AgentMode::Sleep);
    assert_eq!(cl.title.as_deref(), Some("Claude 历史会话标题"));
    assert_eq!(cl.last_message.as_deref(), Some("Claude 历史会话已收尾。"));

    let cx = agents.iter().find(|a| a.id == "cx-finished-03").unwrap();
    assert_eq!(cx.mode, AgentMode::Sleep);
    assert_eq!(cx.title.as_deref(), Some("Codex 索引标题"));
    assert_eq!(cx.last_message.as_deref(), Some("Codex 历史会话完成。"));

    let dsh = agents.iter().find(|a| a.id == "dsh-finished-04").unwrap();
    assert_eq!(dsh.mode, AgentMode::Sleep);
    assert_eq!(dsh.title.as_deref(), Some("DeepSeek 历史标题"));
    assert_eq!(dsh.last_message.as_deref(), Some("DeepSeek 已完成分析。"));
}

#[test]
fn v021_s7_scheduled_task_userid_gbk_decode_and_live_temp_create_delete() {
    use island_core::installer::{
        decode_windows_console_bytes, generate_scheduled_task_xml_for_user,
        install_scheduled_task, uninstall_scheduled_task,
    };

    // 1. XML MUST include <UserId> in BOTH LogonTrigger and Principal
    let exe = std::path::Path::new(r"C:\Users\demo\AppData\Local\AgentIsland\bin\agent-island-desktop.exe");
    let xml = generate_scheduled_task_xml_for_user(exe, Some(r"MYPC\alice"));
    assert_eq!(
        xml.matches("<UserId>MYPC\\alice</UserId>").count(),
        2,
        "expected <UserId> in both LogonTrigger and Principal:\n{}",
        xml
    );

    // 2. GBK decoding of real Windows zh-CN schtasks error bytes ("错误: 拒绝访问。")
    #[cfg(windows)]
    {
        let gbk_bytes: &[u8] = &[
            0xB4, 0xED, 0xCE, 0xF3, 0x3A, 0x20, 0xBE, 0xDC, 0xBE, 0xF8, 0xB7, 0xC3, 0xCE, 0xCA,
            0xA1, 0xA3,
        ];
        let decoded = decode_windows_console_bytes(gbk_bytes);
        assert!(
            !decoded.contains('\u{FFFD}'),
            "GBK decode must not produce replacement chars: {:?}",
            decoded
        );
        assert_eq!(decoded, "错误: 拒绝访问。");
    }

    // 3. Live non-admin Task Scheduler create + immediate delete with a temporary task name!
    #[cfg(windows)]
    {
        let tmp_name = format!(
            "AgentIslandTestTmp_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let cur_exe = std::env::current_exe().unwrap();
        let create_res = install_scheduled_task(&cur_exe, &tmp_name);
        let del_res = uninstall_scheduled_task(&tmp_name);
        assert!(
            create_res.is_ok(),
            "per-user schtasks /Create must succeed without admin: {:?}",
            create_res
        );
        assert!(
            del_res.unwrap_or(false),
            "temporary scheduled task {} must be deleted cleanly",
            tmp_name
        );
    }
}

fn write_agy_transcript(user_home: &std::path::Path, conv_id: &str, ts: &str, title: &str, last: &str) {
    let logs = user_home
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join(conv_id)
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let lines = [
        serde_json::json!({ "type": "USER_INPUT", "status": "DONE", "created_at": ts, "content": title }).to_string(),
        serde_json::json!({ "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": ts, "content": last }).to_string(),
    ]
    .join("\n");
    std::fs::write(logs.join("transcript.jsonl"), lines + "\n").unwrap();
}

fn register_and_bind(home: &std::path::Path, port: u16, proj_path: &str, conv_id: &str) -> serde_json::Value {
    island_core::http_client::post_json_fast_with_home(
        home,
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: proj_path.to_string(),
            name: Some("AgentIsland".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("antigravity".to_string()),
        },
        500,
    )
    .unwrap();
    let raw = island_core::http_client::post_json_fast_with_home(
        home,
        port,
        "/v1/bind",
        &BindSessionRequest {
            project: "agentisland".to_string(),
            session_id: conv_id.to_string(),
            harness: "antigravity".to_string(),
            title: None,
        },
        1000,
    )
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// Binding a conversation that finished long ago keeps the binding but does not put a
/// "可以收了" character on the island (scanning and binding old chats must not flood it).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bind_long_finished_session_keeps_binding_but_stays_hidden() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();
    let old_ts = (Utc::now() - chrono::Duration::hours(6)).to_rfc3339();
    write_agy_transcript(user_home.path(), "agy-old-01", &old_ts, "很久以前的对话", "早就做完了。");

    let daemon = island_core::server::start_daemon(home.path().to_path_buf(), 0, Some(user_home.path().to_path_buf()))
        .await
        .unwrap();
    daemon.wait_for_recovery().await;
    let resp = register_and_bind(home.path(), daemon.handle.port, &proj_path, "agy-old-01");
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["promoted"], false);

    let snap = daemon.handle.snapshot();
    assert!(snap.projects[0].agents.is_empty(), "6h-old finished conversation must not be shown");
    let bindings = std::fs::read_to_string(home.path().join("bindings.json")).unwrap();
    assert!(bindings.contains("agy-old-01"), "binding must still be persisted");
}

/// After the island restarts, a bound conversation that finished recently is restored from its
/// own native file, even when the generic recent-file scan does not find it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_restores_recently_finished_bound_session() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();
    let ts = (Utc::now() - chrono::Duration::minutes(20)).to_rfc3339();
    // Real machine: 160+ Antigravity conversations, many touched within 24h. The bound one
    // must come back even when its directory name sorts after dozens of others.
    for i in 0..35 {
        write_agy_transcript(user_home.path(), &format!("aaa-other-{:02}", i), &ts, "别的对话", "做完了。");
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    write_agy_transcript(user_home.path(), "zzz-recent-01", &ts, "v0.2 实施", "全部完成并推送。");

    {
        let daemon = island_core::server::start_daemon(home.path().to_path_buf(), 0, Some(user_home.path().to_path_buf()))
            .await
            .unwrap();
        daemon.wait_for_recovery().await;
        let resp = register_and_bind(home.path(), daemon.handle.port, &proj_path, "zzz-recent-01");
        assert_eq!(resp["promoted"], true);
        assert_eq!(daemon.handle.snapshot().projects[0].agents.len(), 1);
    }

    // Fresh daemon on the same island home = restart.
    let daemon = island_core::server::start_daemon(home.path().to_path_buf(), 0, Some(user_home.path().to_path_buf()))
        .await
        .unwrap();
    daemon.wait_for_recovery().await;
    let snap = daemon.handle.snapshot();
    let agents = &snap.projects[0].agents;
    assert_eq!(agents.len(), 1, "bound conversation must come back after restart");
    assert_eq!(agents[0].id, "zzz-recent-01");
    assert_eq!(agents[0].mode, AgentMode::Sleep);
    assert_eq!(agents[0].last_message.as_deref(), Some("全部完成并推送。"));
}
