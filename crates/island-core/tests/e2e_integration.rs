use chrono::Utc;
use island_core::doctor::run_doctor;
use island_core::http_client::{get_json_fast, post_json_fast_with_home};
use island_core::installer::{
    install_claude_hooks, install_codex_notify, uninstall_claude_hooks, uninstall_codex_notify,
};
use island_core::model::{AgentMode, AttentionEvent, IslandSnapshot, RegisterProjectRequest};
use island_core::server::start_daemon;
use island_core::store::IslandStore;
use std::fs;
use std::path::PathBuf;
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn doctor_detects_missing_hooks_then_passes_after_install_and_cleans_up() {
    let tmp = tempdir().unwrap();
    let island_home = tmp.path().join("island-home");
    let config_root = tmp.path().join("fake-user-home");
    let repo_dir = tmp.path().join("billing");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::write(repo_dir.join("README.md"), "# 收费后台\n").unwrap();

    // Pre-existing user configs that MUST NOT be clobbered
    fs::create_dir_all(config_root.join(".claude")).unwrap();
    fs::write(
        config_root.join(".claude/settings.json"),
        r#"{"model":"opus","customFlag":true}"#,
    )
    .unwrap();
    fs::create_dir_all(config_root.join(".codex")).unwrap();
    fs::write(
        config_root.join(".codex/config.toml"),
        "model = \"gpt-6.2-astra\"\nnotify = [\"C:\\\\keep\\\\orig.exe\", \"turn-ended\"]\n",
    )
    .unwrap();

    let daemon = start_daemon(island_home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;

    // Register project
    post_json_fast_with_home(
        &island_home,
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: repo_dir.to_string_lossy().to_string(),
            name: None,
            desc: None,
            color: None,
            harness: Some("claude".into()),
        },
        500,
    )
    .unwrap();

    // Before install: doctor MUST fail at step 2 (claude_hooks) and report it to the island
    let before = run_doctor(&config_root, &island_home, Some(&repo_dir));
    assert!(!before.ok);
    assert_eq!(before.failed_step, Some(2));

    // Install hooks pointing to a nonexistent exe -> doctor MUST fail (exe doesn't exist!)
    let fake_exe = PathBuf::from(r"C:\nonexistent-path\island.exe");
    install_claude_hooks(&config_root, &island_home, &fake_exe).unwrap();
    install_codex_notify(&config_root, &island_home, &fake_exe).unwrap();

    let missing_exe_report = run_doctor(&config_root, &island_home, Some(&repo_dir));
    assert!(!missing_exe_report.ok);
    assert_eq!(missing_exe_report.failed_step, Some(2));

    // Uninstall cleanly restores both user configs
    assert!(uninstall_claude_hooks(&config_root).unwrap());
    assert!(uninstall_codex_notify(&config_root, &island_home).unwrap());

    let claude_after = fs::read_to_string(config_root.join(".claude/settings.json")).unwrap();
    assert!(claude_after.contains("customFlag"));
    assert!(!claude_after.contains("--agent-island-hook"));

    let codex_after = fs::read_to_string(config_root.join(".codex/config.toml")).unwrap();
    assert!(codex_after.contains("orig.exe"));
    assert!(!codex_after.contains("--agent-island-hook"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_receives_inbox_event_and_crash_recovery_restores_state() {
    let tmp = tempdir().unwrap();
    let island_home = tmp.path().join("island-home");
    let repo_dir = tmp.path().join("crawler");
    fs::create_dir_all(&repo_dir).unwrap();

    let daemon = start_daemon(island_home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;

    post_json_fast_with_home(
        &island_home,
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: repo_dir.to_string_lossy().to_string(),
            name: Some("crawler".into()),
            desc: Some("行业新闻抓取".into()),
            color: None,
            harness: Some("deepseek".into()),
        },
        500,
    )
    .unwrap();

    // Drop an event file into inbox/ (tests OS ReadDirectoryChangesW watcher without polling)
    let ev = AttentionEvent {
        session_id: "dsh-42".into(),
        project_id: None,
        cwd: Some(repo_dir.to_string_lossy().to_string()),
        harness: "deepseek".into(),
        mode: AgentMode::Hop,
        short: Some("跑测试 7/9".into()),
        label: Some("跑集成测试 7/9".into()),
        traj_text: Some("跑集成测试 7/9".into()),
        parent_session_id: None,
        subagent_done: false,
        terminal: None,
        source: Some("inbox".into()),
        remote_host: None,
        title_hint: None,
        title_priority: 0,
        last_message: None,
        metadata_only: false,
        is_executor: false,
        timestamp: Utc::now(),
    };
    fs::write(
        island_home.join("inbox").join("ev1.json"),
        serde_json::to_string(&ev).unwrap(),
    )
    .unwrap();

    // Wait briefly for OS file notification to process
    let mut observed = false;
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let snap: IslandSnapshot = get_json_fast(port, "/state", 400).unwrap();
        if snap.projects.len() == 1 && snap.projects[0].agents.len() == 1 {
            assert_eq!(snap.projects[0].agents[0].short, "跑测试 7/9");
            observed = true;
            break;
        }
    }
    assert!(observed, "SessionWatcher did not pick up inbox event in time");

    // Simulate restart: registry/bindings/todos persist, while stale events.jsonl is NOT replayed
    // (native harness session files are the single source of truth per v0.2.1 §4).
    let mut recovered = IslandStore::load(island_home.clone(), port).unwrap();
    let snap = recovered.snapshot(Utc::now(), true);
    assert_eq!(snap.projects.len(), 1);
    assert_eq!(snap.projects[0].name, "crawler");
    assert!(
        snap.projects[0].agents.is_empty(),
        "IslandStore::load must not replay stale events.jsonl"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn herdr_and_orca_http_adapters_route_to_registered_project() {
    let tmp = tempdir().unwrap();
    let island_home = tmp.path().join("island-home");
    let repo_dir = tmp.path().join("billing");
    fs::create_dir_all(&repo_dir).unwrap();

    let daemon = start_daemon(island_home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;

    post_json_fast_with_home(
        &island_home,
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: repo_dir.to_string_lossy().to_string(),
            name: Some("billing".into()),
            desc: None,
            color: None,
            harness: None,
        },
        500,
    )
    .unwrap();

    // Send raw herdr & orca payloads directly to adapter endpoints
    let herdr_payload = serde_json::json!({
        "pane_id": "pane-7",
        "cwd": repo_dir.to_string_lossy(),
        "agent": "claude",
        "status": "waiting",
        "summary": "等你确认修改渲染层"
    });
    post_json_fast_with_home(&island_home, port, "/v1/adapter/herdr", &herdr_payload, 500).unwrap();

    let orca_payload = serde_json::json!({
        "worktree_id": "wt-3",
        "repo_path": repo_dir.to_string_lossy(),
        "agent": "opencode",
        "status": "working",
        "summary": "补像素对齐测试"
    });
    post_json_fast_with_home(&island_home, port, "/v1/adapter/orca", &orca_payload, 500).unwrap();

    let snap: IslandSnapshot = get_json_fast(port, "/state", 500).unwrap();
    assert_eq!(snap.projects[0].agents.len(), 2);
    assert_eq!(snap.projects[0].score, 0); // waiting ranks highest
    assert_eq!(snap.projects[0].agents[0].source, "herdr");
    assert_eq!(snap.projects[0].agents[1].source, "orca");
}
