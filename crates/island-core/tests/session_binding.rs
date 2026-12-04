use chrono::{Duration, Utc};
use island_core::http_client::{get_json_fast, post_json_fast_with_home};
use island_core::installer::{install_agent_skills, uninstall_agent_skills};
use island_core::model::*;
use island_core::server::start_daemon;
use island_core::store::IslandStore;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;

fn make_event(
    session_id: &str,
    harness: &str,
    project_id: Option<&str>,
    cwd: Option<&str>,
    mode: AgentMode,
    label: &str,
    ts: chrono::DateTime<Utc>,
) -> AttentionEvent {
    AttentionEvent {
        session_id: session_id.to_string(),
        project_id: project_id.map(ToString::to_string),
        cwd: cwd.map(ToString::to_string),
        harness: harness.to_string(),
        mode,
        short: Some(label.chars().take(11).collect()),
        label: Some(label.to_string()),
        traj_text: Some(label.to_string()),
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
        timestamp: ts,
    }
}

#[test]
fn same_cwd_two_claude_sessions_route_by_binding_priority() {
    let dir = tempdir().unwrap();
    let shared_cwd = dir.path().join("shared-workspace");
    let proj_a_dir = dir.path().join("proj-a");
    let proj_b_dir = dir.path().join("proj-b");
    fs::create_dir_all(&shared_cwd).unwrap();
    fs::create_dir_all(&proj_a_dir).unwrap();
    fs::create_dir_all(&proj_b_dir).unwrap();

    let mut store = IslandStore::load(dir.path().join("island-home"), 19876).unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj_a_dir.to_string_lossy().to_string(),
            name: Some("Alpha".into()),
            desc: Some("支付服务".into()),
            color: None,
            harness: None,
        })
        .unwrap();
    store
        .register_project(RegisterProjectRequest {
            path: proj_b_dir.to_string_lossy().to_string(),
            name: Some("Beta".into()),
            desc: Some("爬虫引擎".into()),
            color: None,
            harness: None,
        })
        .unwrap();

    let shared_str = shared_cwd.to_string_lossy().to_string();
    let now = Utc::now();

    // Both sessions start in the SAME unregistered cwd -> go to unbound pool, not dropped
    assert!(!store.apply_event(make_event(
        "sess-a",
        "claude",
        None,
        Some(&shared_str),
        AgentMode::Hop,
        "改支付接口",
        now,
    )));
    assert!(!store.apply_event(make_event(
        "sess-b",
        "claude",
        None,
        Some(&shared_str),
        AgentMode::Wait,
        "等你确认删表",
        now + Duration::seconds(1),
    )));

    // Sessions list shows both unbound sessions
    let listed = store.list_sessions(now + Duration::seconds(2));
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|s| s.project_id.is_none()));

    // Bind sess-a -> alpha and sess-b -> beta: both immediately promote with their live state & title!
    let res_a = store
        .bind_session(BindSessionRequest {
            project: "alpha".into(),
            session_id: "sess-a".into(),
            harness: "claude".into(),
            title: Some("重构支付回调".into()),
        })
        .unwrap();
    assert!(res_a.promoted);
    assert_eq!(res_a.binding.project_id, "alpha");

    let res_b = store
        .bind_session(BindSessionRequest {
            project: "beta".into(),
            session_id: "sess-b".into(),
            harness: "claude".into(),
            title: Some("修反爬策略".into()),
        })
        .unwrap();
    assert!(res_b.promoted);
    assert_eq!(res_b.binding.project_id, "beta");

    let snap = store.snapshot(now + Duration::seconds(3), true);
    assert_eq!(snap.projects.len(), 2);
    // Beta has Wait so sorts first
    assert_eq!(snap.projects[0].id, "beta");
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.projects[0].agents[0].id, "sess-b");
    assert_eq!(snap.projects[0].agents[0].mode, AgentMode::Wait);
    assert_eq!(snap.projects[0].agents[0].title.as_deref(), Some("修反爬策略"));

    assert_eq!(snap.projects[1].id, "alpha");
    assert_eq!(snap.projects[1].agents.len(), 1);
    assert_eq!(snap.projects[1].agents[0].id, "sess-a");
    assert_eq!(snap.projects[1].agents[0].mode, AgentMode::Hop);
    assert_eq!(snap.projects[1].agents[0].title.as_deref(), Some("重构支付回调"));

    // Binding beats explicit project_id and cwd!
    assert!(store.apply_event(make_event(
        "sess-a",
        "claude",
        Some("beta"),
        Some(&proj_b_dir.to_string_lossy()),
        AgentMode::Think,
        "继续查日志",
        now + Duration::seconds(5),
    )));
    let snap2 = store.snapshot(now + Duration::seconds(5), true);
    let alpha = snap2.projects.iter().find(|p| p.id == "alpha").unwrap();
    assert_eq!(alpha.agents[0].mode, AgentMode::Think);
    assert_eq!(alpha.agents[0].label, "继续查日志");
}

#[test]
fn binding_auto_registers_path_persists_survives_session_end_and_clears_on_project_remove() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("island-home");
    let new_proj = dir.path().join("fresh-repo");
    fs::create_dir_all(&new_proj).unwrap();
    fs::write(new_proj.join("README.md"), "# 语音助手\n").unwrap();

    let mut store = IslandStore::load(home.clone(), 19876).unwrap();
    let res = store
        .bind_session(BindSessionRequest {
            project: new_proj.to_string_lossy().to_string(),
            session_id: "conv-agy-1".into(),
            harness: "antigravity".into(),
            title: Some("排查语音延迟".into()),
        })
        .unwrap();
    assert_eq!(res.project.name, "fresh-repo");
    assert_eq!(res.project.desc, "语音助手");
    assert!(home.join("bindings.json").exists());

    // Session finishes (Sleep) and retires (gone) -> binding MUST remain (Claude/agent resume)
    let now = Utc::now();
    assert!(store.apply_event(make_event(
        "conv-agy-1",
        "antigravity",
        None,
        None,
        AgentMode::Sleep,
        "修好了",
        now,
    )));
    let keys = store.mark_project_seen(&res.project.id);
    store.finish_leaving(&keys);
    assert_eq!(store.bindings().len(), 1);

    // Reload from disk -> binding survives restart
    let mut reloaded = IslandStore::load(home.clone(), 19876).unwrap();
    assert_eq!(reloaded.bindings().len(), 1);
    assert_eq!(reloaded.bindings()[0].title, "排查语音延迟");

    // Resume same session ID -> still routes to fresh-repo
    assert!(reloaded.apply_event(make_event(
        "conv-agy-1",
        "antigravity",
        None,
        None,
        AgentMode::Hop,
        "补单测",
        now + Duration::seconds(10),
    )));
    let snap = reloaded.snapshot(now + Duration::seconds(10), true);
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.projects[0].agents[0].title.as_deref(), Some("排查语音延迟"));

    // Update title via report --title
    assert!(reloaded
        .update_session_title("conv-agy-1", Some("antigravity"), "压测验证")
        .unwrap());
    let snap2 = reloaded.snapshot(now + Duration::seconds(11), true);
    assert_eq!(snap2.projects[0].agents[0].title.as_deref(), Some("压测验证"));

    // Remove project -> deletes its bindings!
    assert!(reloaded.remove_project(&res.project.id).unwrap());
    assert!(reloaded.bindings().is_empty());
    let reloaded2 = IslandStore::load(home, 19876).unwrap();
    assert!(reloaded2.bindings().is_empty());
}

#[test]
fn unbound_pool_caps_at_200_and_prunes_after_24h() {
    let dir = tempdir().unwrap();
    let mut store = IslandStore::load(dir.path().join("home"), 19876).unwrap();
    let now = Utc::now();

    // Insert one expired session (25h ago)
    store.apply_event(make_event(
        "expired-sess",
        "claude",
        None,
        Some(r"C:\unregistered"),
        AgentMode::Think,
        "旧会话",
        now - Duration::hours(25),
    ));

    // Insert 205 fresh sessions
    for i in 0..205 {
        store.apply_event(make_event(
            &format!("s-{:03}", i),
            "claude",
            None,
            Some(r"C:\unregistered"),
            AgentMode::Hop,
            "干活中",
            now + Duration::milliseconds(i as i64),
        ));
    }

    let sessions = store.list_sessions(now + Duration::seconds(5));
    assert_eq!(sessions.len(), 200);
    assert!(!sessions.iter().any(|s| s.session_id == "expired-sess"));
    // Oldest 5 (s-000..s-004) evicted, newest s-204 retained
    assert!(sessions.iter().any(|s| s.session_id == "s-204"));
    assert!(!sessions.iter().any(|s| s.session_id == "s-000"));
}

#[test]
fn unbind_removes_binding_and_detaches_session_from_project() {
    let dir = tempdir().unwrap();
    let proj = dir.path().join("p1");
    fs::create_dir_all(&proj).unwrap();
    let mut store = IslandStore::load(dir.path().join("home"), 19876).unwrap();

    store
        .bind_session(BindSessionRequest {
            project: proj.to_string_lossy().to_string(),
            session_id: "sid-99".into(),
            harness: "codex".into(),
            title: Some("做压测".into()),
        })
        .unwrap();

    let now = Utc::now();
    assert!(store.apply_event(make_event(
        "sid-99",
        "codex",
        None,
        Some(r"C:\other-dir"),
        AgentMode::Hop,
        "跑脚本",
        now,
    )));
    assert_eq!(store.snapshot(now, true).projects[0].agents.len(), 1);

    assert!(store.unbind_session("sid-99", Some("codex")).unwrap());
    assert!(store.bindings().is_empty());
    assert_eq!(store.snapshot(now, true).projects[0].agents.len(), 0);
    // Session moved back to unbound pool (still visible in list_sessions)
    let listed = store.list_sessions(now);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, "sid-99");
    assert!(listed[0].project_id.is_none());
}

#[test]
fn codex_rollout_fallback_picks_latest_main_session_skipping_subthreads() {
    let dir = tempdir().unwrap();
    let sessions_dir = dir.path().join("2026").join("12").join("04");
    fs::create_dir_all(&sessions_dir).unwrap();

    let target_cwd = dir.path().join("my-repo");
    fs::create_dir_all(&target_cwd).unwrap();
    let cwd_json = serde_json::to_string(&target_cwd.to_string_lossy().to_string()).unwrap();

    // Main rollout
    let main_file = sessions_dir.join("rollout-2026-12-04T13-11-03-main-uuid.jsonl");
    fs::write(
        &main_file,
        format!(
            r#"{{"timestamp":"2026-12-04T05:11:03Z","type":"session_meta","payload":{{"id":"main-uuid-1111","cwd":{}}}}}"#,
            cwd_json
        ),
    )
    .unwrap();

    // Sleep slightly so subthread has a newer mtime
    std::thread::sleep(std::time::Duration::from_millis(30));

    // Newer subthread rollout (has parent_thread_id -> MUST be skipped!)
    let sub_file = sessions_dir.join("rollout-2026-12-04T13-25-30-sub-uuid.jsonl");
    fs::write(
        &sub_file,
        format!(
            r#"{{"timestamp":"2026-12-04T05:25:30Z","type":"session_meta","payload":{{"id":"sub-uuid-2222","parent_thread_id":"main-uuid-1111","cwd":{}}}}}"#,
            cwd_json
        ),
    )
    .unwrap();

    let found = island_core::adapters::codex::find_latest_rollout_session_for_cwd(
        dir.path(),
        &target_cwd.to_string_lossy(),
    );
    assert_eq!(found.as_deref(), Some("main-uuid-1111"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_http_bind_sessions_projects_and_title_roundtrip() {
    let dir = tempdir().unwrap();
    let proj_dir = dir.path().join("demo-proj");
    fs::create_dir_all(&proj_dir).unwrap();
    fs::write(proj_dir.join("README.md"), "# 测试项目\n").unwrap();

    let home = dir.path().join("home");
    let daemon = start_daemon(home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;

    // Event arrives before bind -> goes to unbound pool
    let ev = make_event(
        "sess-http-1",
        "claude",
        None,
        Some(r"C:\shared"),
        AgentMode::Hop,
        "修状态机",
        Utc::now(),
    );
    post_json_fast_with_home(&home, port, "/v1/event", &ev, 500).unwrap();

    let sessions: Vec<SessionSummary> = get_json_fast(port, "/v1/sessions", 500).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "sess-http-1");
    assert!(sessions[0].project_id.is_none());

    // Bind via HTTP (auto-registers project)
    let bind_req = BindSessionRequest {
        project: proj_dir.to_string_lossy().to_string(),
        session_id: "sess-http-1".into(),
        harness: "claude".into(),
        title: Some("实现会话绑定".into()),
    };
    let bind_resp: Value =
        serde_json::from_str(&post_json_fast_with_home(&home, port, "/v1/bind", &bind_req, 500).unwrap()).unwrap();
    assert_eq!(bind_resp["ok"], true);
    assert_eq!(bind_resp["promoted"], true);

    let projects: Vec<Project> = get_json_fast(port, "/v1/projects", 500).unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].name, "demo-proj");

    // Update title via HTTP
    let title_req = UpdateSessionTitleRequest {
        session_id: "sess-http-1".into(),
        harness: Some("claude".into()),
        title: "补完绑定单测".into(),
    };
    post_json_fast_with_home(&home, port, "/v1/sessions/title", &title_req, 500).unwrap();

    let snap: IslandSnapshot = get_json_fast(port, "/state", 500).unwrap();
    assert_eq!(snap.projects[0].agents[0].title.as_deref(), Some("补完绑定单测"));

    // Unbind via HTTP
    let unbind_req = UnbindSessionRequest {
        session_id: "sess-http-1".into(),
        harness: Some("claude".into()),
    };
    post_json_fast_with_home(&home, port, "/v1/unbind", &unbind_req, 500).unwrap();

    let snap_after: IslandSnapshot = get_json_fast(port, "/state", 500).unwrap();
    assert!(snap_after.projects[0].agents.is_empty());
}

#[test]
fn install_agent_skills_writes_to_all_harness_locations_with_absolute_exe() {
    let dir = tempdir().unwrap();
    let exe = PathBuf::from(r"C:\Users\test\AppData\Local\AgentIsland\bin\island.exe");
    let written = install_agent_skills(dir.path(), &exe).unwrap();
    assert_eq!(written.len(), 4);
    for p in &written {
        assert!(p.exists(), "expected skill at {}", p.display());
        let content = fs::read_to_string(p).unwrap();
        assert!(content.contains("C:/Users/test/AppData/Local/AgentIsland/bin/island.exe"));
        assert!(content.contains("projects"));
        assert!(content.contains("bind"));
        assert!(content.contains("doctor"));
    }
    let removed = uninstall_agent_skills(dir.path()).unwrap();
    assert_eq!(removed, 4);
}
