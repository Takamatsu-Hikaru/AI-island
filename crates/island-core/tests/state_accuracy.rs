use chrono::{Duration, Utc};
use island_core::adapters::herdr_orca::{parse_herdr_events, parse_orca_events};
use island_core::adapters::{record_unknown_event, reset_drift_tracker};
use island_core::http_client::{get_json_fast, post_json_fast_with_home};
use island_core::model::*;
use island_core::replay::replay_path;
use island_core::server::start_daemon;
use island_core::store::IslandStore;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

fn fixtures_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"))
}

#[test]
fn replays_claude_fixture_with_exact_timeline_sidechain_isolation_and_interruption() {
    let report = replay_path(&fixtures_dir().join("claude/session_full.jsonl"), Some("claude")).unwrap();
    assert_eq!(report.files_processed, 1);
    assert_eq!(report.sessions.len(), 1);

    let s = &report.sessions[0];
    assert_eq!(s.harness, "claude");
    assert_eq!(s.session_id, "11111111-1111-4111-8111-111111111111");
    // custom-title (40) beats ai-title (30) and first prompt (10)
    assert_eq!(s.title.as_deref(), Some("Placeholder custom title"));
    // Subagent sidechain emitted 2 subagent events without becoming a top-level session
    assert_eq!(s.subagent_events, 2);
    // Exactly 1 Wait (AskUserQuestion)
    assert_eq!(s.wait_count, 1);
    // Final mode after `[Request interrupted by user]` is Sleep
    assert_eq!(s.final_mode, AgentMode::Sleep);

    let top_modes: Vec<AgentMode> = s
        .timeline
        .iter()
        .filter(|pt| pt.parent_session_id.is_none())
        .map(|pt| pt.mode)
        .collect();
    assert_eq!(
        top_modes,
        vec![
            AgentMode::Think, // user prompt
            AgentMode::Hop,   // Read
            AgentMode::Think, // tool_result
            AgentMode::Wait,  // AskUserQuestion
            AgentMode::Think, // user answer
            AgentMode::Hop,   // Edit
            AgentMode::Sleep, // end_turn
            AgentMode::Think, // second user prompt
            AgentMode::Hop,   // Bash
            AgentMode::Sleep, // [Request interrupted by user]
        ]
    );
}

#[test]
fn replays_codex_fixtures_suppresses_guardian_nests_subthread_and_ignores_followup_task_as_wait() {
    let report = replay_path(&fixtures_dir().join("codex"), Some("codex")).unwrap();
    assert_eq!(report.files_processed, 3);
    // ONLY 1 top-level session! Guardian is suppressed; Fermat subthread attaches under main session!
    assert_eq!(report.sessions.len(), 1);

    let s = &report.sessions[0];
    assert_eq!(s.session_id, "01a20000-0000-7000-8000-000000000001");
    assert_eq!(s.wait_count, 1); // ONLY request_user_input_async; followup_task is Hop!
    assert_eq!(s.subagent_events, 3); // Fermat subthread events attached to main session
    assert_eq!(s.final_mode, AgentMode::Sleep); // turn_aborted -> Sleep

    // Ensure no raw JSON leaked into any label
    for pt in &s.timeline {
        assert!(!pt.label.contains("risk_level"), "guardian JSON leaked: {}", pt.label);
    }

    let top_modes: Vec<AgentMode> = s
        .timeline
        .iter()
        .filter(|pt| pt.parent_session_id.is_none())
        .map(|pt| pt.mode)
        .collect();
    assert_eq!(
        top_modes,
        vec![
            AgentMode::Think, // task_started
            AgentMode::Think, // reasoning
            AgentMode::Hop,   // followup_task (NOT Wait!)
            AgentMode::Hop,   // exec
            AgentMode::Wait,  // request_user_input_async
            AgentMode::Hop,   // apply_patch
            AgentMode::Sleep, // task_complete
            AgentMode::Think, // second task_started
            AgentMode::Hop,   // exec
            AgentMode::Sleep, // turn_aborted
        ]
    );
}

#[test]
fn replays_antigravity_fixture_with_focus_ask_question_and_canceled() {
    let report = replay_path(
        &fixtures_dir().join("antigravity/transcript.jsonl"),
        Some("antigravity"),
    )
    .unwrap();
    assert_eq!(report.sessions.len(), 1);
    let s = &report.sessions[0];
    assert_eq!(s.wait_count, 1); // ask_question
    assert_eq!(s.final_mode, AgentMode::Sleep); // CANCELED -> Sleep

    let modes: Vec<AgentMode> = s.timeline.iter().map(|pt| pt.mode).collect();
    assert_eq!(
        modes,
        vec![
            AgentMode::Think, // USER_INPUT
            AgentMode::Hop,   // update_focus
            AgentMode::Hop,   // GENERIC RUNNING
            AgentMode::Wait,  // ask_question
            AgentMode::Think, // USER_INPUT
            AgentMode::Hop,   // edit_file
            AgentMode::Sleep, // final PLANNER_RESPONSE
            AgentMode::Think, // second USER_INPUT
            AgentMode::Sleep, // GENERIC CANCELED
        ]
    );
}

#[test]
fn replays_real_zstd_compressed_deepseek_v4_fixture() {
    let report = replay_path(
        &fixtures_dir().join("deepseek/session.v4.jsonl.zstd"),
        Some("deepseek"),
    )
    .unwrap();
    assert_eq!(report.sessions.len(), 1);
    let s = &report.sessions[0];
    assert_eq!(s.session_id, "session-dsh-0001");
    assert_eq!(s.title.as_deref(), Some("Placeholder DSH Title"));
    assert_eq!(s.final_mode, AgentMode::Sleep);
    assert!(s.timeline.iter().any(|p| p.mode == AgentMode::Hop));
    assert!(s.timeline.iter().any(|p| p.mode == AgentMode::Sleep));
}

#[test]
fn parses_herdr_v22_snapshot_and_orca_agent_list_fixtures() {
    let herdr_raw = fs::read_to_string(fixtures_dir().join("herdr/snapshot.json")).unwrap();
    let hevs = parse_herdr_events(&herdr_raw);
    assert_eq!(hevs.len(), 2);
    assert_eq!(hevs[0].mode, AgentMode::Wait);
    assert_eq!(hevs[0].harness, "claude");
    assert_eq!(hevs[1].mode, AgentMode::Hop);
    assert_eq!(hevs[1].harness, "codex");

    let orca_raw = fs::read_to_string(fixtures_dir().join("orca/agent_list.json")).unwrap();
    let oevs = parse_orca_events(&orca_raw);
    assert_eq!(oevs.len(), 2);
    assert_eq!(oevs[0].mode, AgentMode::Wait);
    assert_eq!(oevs[0].title_hint.as_deref(), Some("Placeholder Orca task"));
    assert_eq!(oevs[1].mode, AgentMode::Hop);
}

#[test]
fn gone_state_persists_across_restart_and_crash_recovery_rebuilds_from_harness_files() {
    let dir = tempdir().unwrap();
    let island_home = dir.path().join("island-home");
    let fake_user_home = dir.path().join("fake-user");
    let proj_dir = fake_user_home.join("demo-app");
    fs::create_dir_all(&proj_dir).unwrap();

    // Place a Claude transcript under fake_user_home/.claude/projects/demo/
    let claude_dir = fake_user_home.join(".claude").join("projects").join("demo");
    fs::create_dir_all(&claude_dir).unwrap();
    let proj_json = serde_json::to_string(&proj_dir.to_string_lossy().to_string()).unwrap();
    let now = Utc::now();
    let t1 = (now - Duration::seconds(30)).to_rfc3339();
    let t2 = (now - Duration::seconds(20)).to_rfc3339();
    fs::write(
        claude_dir.join("s-recover.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"custom-title\",\"customTitle\":\"Recovery test\",\"sessionId\":\"s-rec-1\"}}\n",
                "{{\"type\":\"user\",\"isSidechain\":false,\"sessionId\":\"s-rec-1\",\"cwd\":{},\"timestamp\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"Run placeholder check\"}}}}\n",
                "{{\"type\":\"assistant\",\"isSidechain\":false,\"sessionId\":\"s-rec-1\",\"cwd\":{},\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"All placeholder checks passed\"}}]}}}}\n"
            ),
            proj_json, t1, proj_json, t2
        ),
    )
    .unwrap();

    // Cold start with NO events.jsonl -> register project and recover directly from harness files!
    let mut store = IslandStore::load(island_home.clone(), 19876).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj_dir.to_string_lossy().to_string(),
            name: Some("demo-app".into()),
            desc: None,
            color: None,
            harness: None,
        })
        .unwrap();
    let recovered_n = store.recover_from_harness_files(&fake_user_home);
    assert!(recovered_n > 0);
    let snap = store.snapshot(Utc::now(), true);
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.projects[0].agents[0].mode, AgentMode::Sleep);
    assert_eq!(
        snap.projects[0].agents[0].title.as_deref(),
        Some("Recovery test")
    );
    assert_eq!(
        snap.projects[0].agents[0].last_message.as_deref(),
        Some("All placeholder checks passed")
    );

    // Retire the completed agent -> persists `gone` in session_state.json
    let keys = store.mark_project_seen("demo-app");
    store.finish_leaving(&keys);
    assert!(island_home.join("session_state.json").exists());

    // Simulate full daemon restart + harness file recovery -> MUST NOT resurrect retired session!
    let mut restarted = IslandStore::load(island_home, 19876).unwrap();
    restarted.recover_from_harness_files(&fake_user_home);
    let snap_after = restarted.snapshot(Utc::now(), true);
    assert!(
        snap_after.projects[0].agents.is_empty(),
        "retired session must not resurrect after restart!"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_driven_pid_exit_marks_active_session_disconnected_without_polling() {
    let dir = tempdir().unwrap();
    let proj = dir.path().join("pid-repo");
    fs::create_dir_all(&proj).unwrap();

    let home = dir.path().join("home");
    let daemon = start_daemon(home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;

    post_json_fast_with_home(
        &home,
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: proj.to_string_lossy().to_string(),
            name: Some("pid-repo".into()),
            desc: None,
            color: None,
            harness: None,
        },
        500,
    )
    .unwrap();

    // Spawn a real short-lived child process (~300ms)
    let mut child = std::process::Command::new("cmd.exe")
        .args(["/C", "ping -n 2 127.0.0.1 >nul"])
        .spawn()
        .unwrap();
    let pid = child.id();

    let ev = AttentionEvent {
        session_id: "pid-sess-1".into(),
        project_id: Some("pid-repo".into()),
        cwd: Some(proj.to_string_lossy().to_string()),
        harness: "claude".into(),
        mode: AgentMode::Hop,
        short: Some("跑构建".into()),
        label: Some("跑构建".into()),
        traj_text: Some("跑构建".into()),
        parent_session_id: None,
        subagent_done: false,
        terminal: Some(TerminalTarget {
            pid: Some(pid),
            ..Default::default()
        }),
        source: Some("hook".into()),
        remote_host: None,
        title_hint: None,
        title_priority: 0,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    };
    post_json_fast_with_home(&home, port, "/v1/event", &ev, 500).unwrap();

    let _ = child.wait();

    // RegisterWaitForSingleObject should flip the session to Disconnected well within 2 seconds!
    let mut disconnected = false;
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let snap: IslandSnapshot = get_json_fast(port, "/state", 400).unwrap();
        if let Some(a) = snap.projects.first().and_then(|p| p.agents.first()) {
            if a.mode == AgentMode::Disconnected {
                disconnected = true;
                break;
            }
        }
    }
    assert!(
        disconnected,
        "expected RegisterWaitForSingleObject to mark exited PID as Disconnected"
    );
}

#[test]
fn on_demand_uncertain_triggers_on_format_drift_and_stale_active() {
    let dir = tempdir().unwrap();
    let proj = dir.path().join("drift-repo");
    fs::create_dir_all(&proj).unwrap();

    let mut store = IslandStore::load(dir.path().join("home"), 19876).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj.to_string_lossy().to_string(),
            name: Some("drift-repo".into()),
            desc: None,
            color: None,
            harness: None,
        })
        .unwrap();

    let now = Utc::now();
    store.apply_event(AttentionEvent {
        session_id: "s-drift".into(),
        project_id: Some("drift-repo".into()),
        cwd: None,
        harness: "custom_drift_harness".into(),
        mode: AgentMode::Hop,
        short: Some("干活".into()),
        label: Some("干活".into()),
        traj_text: None,
        parent_session_id: None,
        subagent_done: false,
        terminal: None,
        source: Some("watcher".into()),
        remote_host: None,
        title_hint: None,
        title_priority: 0,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: now,
    });

    // Fresh: Hop
    assert_eq!(
        store.snapshot(now + Duration::seconds(5), true).projects[0].agents[0].mode,
        AgentMode::Hop
    );
    // 15 min later with no new events: computed as Uncertain on-demand in snapshot!
    assert_eq!(
        store.snapshot(now + Duration::minutes(15), true).projects[0].agents[0].mode,
        AgentMode::Uncertain
    );

    // Format drift on that harness -> Uncertain immediately even when fresh!
    reset_drift_tracker();
    record_unknown_event("custom_drift_harness", "v2_unknown_a");
    record_unknown_event("custom_drift_harness", "v2_unknown_b");
    record_unknown_event("custom_drift_harness", "v2_unknown_c");
    assert_eq!(
        store.snapshot(now + Duration::seconds(5), true).projects[0].agents[0].mode,
        AgentMode::Uncertain
    );
    reset_drift_tracker();
}
