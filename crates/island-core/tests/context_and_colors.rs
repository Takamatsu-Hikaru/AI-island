use chrono::Utc;
use island_core::adapters::{antigravity, claude, codex};
use island_core::model::*;
use island_core::store::IslandStore;
use std::fs;
use tempfile::tempdir;

#[test]
fn harness_colors_match_spec_and_antigravity_purple_is_removed_from_fallback_pool() {
    assert_eq!(known_harness_color("claude"), Some("#E8906B"));
    assert_eq!(known_harness_color("codex"), Some("#7FA7E0"));
    assert_eq!(known_harness_color("deepseek"), Some("#5CC3A0"));
    assert_eq!(known_harness_color("antigravity"), Some("#B4A7F5"));
    assert!(
        !FALLBACK_HARNESS_COLORS.contains(&"#B4A7F5"),
        "#B4A7F5 must be removed from FALLBACK_HARNESS_COLORS"
    );

    // Unknown harnesses get fallback colors without colliding with #B4A7F5
    let dir = tempdir().unwrap();
    let proj = dir.path().join("p");
    fs::create_dir_all(&proj).unwrap();
    let mut store = IslandStore::load(dir.path().join("home"), 19876).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj.to_string_lossy().to_string(),
            name: Some("p".into()),
            desc: None,
            color: None,
            harness: None,
        })
        .unwrap();

    for (sid, h) in [
        ("s1", "claude"),
        ("s2", "codex"),
        ("s3", "antigravity"),
        ("s4", "unknown-a"),
        ("s5", "unknown-b"),
        ("s6", "unknown-c"),
    ] {
        store.apply_event(AttentionEvent {
            session_id: sid.into(),
            project_id: Some("p".into()),
            cwd: None,
            harness: h.into(),
            mode: AgentMode::Hop,
            short: Some("跑任务".into()),
            label: None,
            traj_text: None,
            parent_session_id: None,
            subagent_done: false,
            terminal: None,
            source: Some("hook".into()),
            remote_host: None,
            title_hint: None,
            title_priority: 0,
            last_message: None,
            metadata_only: false,
            is_executor: false,
            timestamp: Utc::now(),
        });
    }

    let snap = store.snapshot(Utc::now(), true);
    let by_h: std::collections::HashMap<_, _> = snap.projects[0]
        .agents
        .iter()
        .map(|a| (a.harness.as_str(), a.color.as_str()))
        .collect();
    assert_eq!(by_h["claude"], "#E8906B");
    assert_eq!(by_h["codex"], "#7FA7E0");
    assert_eq!(by_h["antigravity"], "#B4A7F5");
    assert_ne!(by_h["unknown-a"], "#B4A7F5");
    assert_ne!(by_h["unknown-b"], "#B4A7F5");
    assert_ne!(by_h["unknown-c"], "#B4A7F5");
}

#[test]
fn title_precedence_bind_beats_custom_beats_ai_beats_session_beats_first_prompt() {
    let dir = tempdir().unwrap();
    let proj = dir.path().join("p");
    fs::create_dir_all(&proj).unwrap();
    let mut store = IslandStore::load(dir.path().join("home"), 19876).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj.to_string_lossy().to_string(),
            name: Some("p".into()),
            desc: None,
            color: None,
            harness: None,
        })
        .unwrap();

    let proj_str = proj.to_string_lossy().to_string();
    let proj_json = serde_json::to_string(&proj_str).unwrap();

    // 1. First user prompt -> priority 10
    let u1 = format!(
        r#"{{"type":"user","isSidechain":false,"sessionId":"s-title","cwd":{},"message":{{"role":"user","content":"First placeholder prompt"}}}}"#,
        proj_json
    );
    store.apply_event(claude::parse_transcript_line(&u1, None).unwrap());
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0]
            .title
            .as_deref(),
        Some("First placeholder prompt")
    );

    // Second user prompt must NOT overwrite first user prompt!
    let u2 = format!(
        r#"{{"type":"user","isSidechain":false,"sessionId":"s-title","cwd":{},"message":{{"role":"user","content":"Second follow-up prompt"}}}}"#,
        proj_json
    );
    store.apply_event(claude::parse_transcript_line(&u2, None).unwrap());
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0]
            .title
            .as_deref(),
        Some("First placeholder prompt")
    );

    // 2. ai-title -> priority 30 beats first prompt
    let ai = r#"{"type":"ai-title","aiTitle":"AI generated title","sessionId":"s-title"}"#;
    let mut ev_ai = claude::parse_transcript_line(ai, Some(&proj_str)).unwrap();
    ev_ai.project_id = Some("p".into());
    store.apply_event(ev_ai);
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0]
            .title
            .as_deref(),
        Some("AI generated title")
    );

    // 3. custom-title -> priority 40 beats ai-title
    let custom = r#"{"type":"custom-title","customTitle":"User custom title","sessionId":"s-title"}"#;
    let mut ev_custom = claude::parse_transcript_line(custom, Some(&proj_str)).unwrap();
    ev_custom.project_id = Some("p".into());
    store.apply_event(ev_custom);
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0]
            .title
            .as_deref(),
        Some("User custom title")
    );

    // 4. bind / report --title -> priority 50 beats custom-title
    store
        .update_session_title("s-title", Some("claude"), "Agent bound title")
        .unwrap();
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0]
            .title
            .as_deref(),
        Some("Agent bound title")
    );
}

#[test]
fn claude_stop_hook_falls_back_to_transcript_tail_and_codex_agy_capture_last_message() {
    let dir = tempdir().unwrap();
    let transcript = dir.path().join("sess.jsonl");
    fs::write(
        &transcript,
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"s-stop\",\"message\":{\"role\":\"user\",\"content\":\"Fix bug\"}}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"s-stop\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"## Summary\\nFixed **bug** cleanly and all checks pass.\"}]}}\n"
        ),
    )
    .unwrap();

    // Stop hook with NO `last_assistant_message` -> reads tail of `transcript_path`!
    let stop_payload = serde_json::json!({
        "session_id": "s-stop",
        "cwd": "C:\\workspace\\demo",
        "hook_event_name": "Stop",
        "transcript_path": transcript.to_string_lossy().to_string()
    })
    .to_string();
    let ev = claude::parse_hook_payload(None, &stop_payload, None).unwrap();
    assert_eq!(ev.mode, AgentMode::Sleep);
    assert_eq!(
        ev.last_message.as_deref(),
        Some("Summary Fixed bug cleanly and all checks pass.")
    );

    // Codex task_complete
    let meta = codex::CodexSessionMeta {
        session_id: "c1".into(),
        cwd: r"C:\workspace\demo".into(),
        parent_thread_id: None,
        is_guardian: false,
        is_exec: false,
        agent_nickname: None,
    };
    let codex_line = r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"Refactored `auth.rs` and passed 12 tests."}}"#;
    let cev = codex::parse_rollout_line(codex_line, &meta).unwrap();
    assert_eq!(
        cev.last_message.as_deref(),
        Some("Refactored auth.rs and passed 12 tests.")
    );

    // Antigravity final PLANNER_RESPONSE
    let agy_line = r#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"Completed **migration** with zero regressions."}"#;
    let aev = antigravity::parse_transcript_line("agy-1", agy_line, Some(r"C:\workspace\demo")).unwrap();
    assert_eq!(
        aev.last_message.as_deref(),
        Some("Completed migration with zero regressions.")
    );
}
