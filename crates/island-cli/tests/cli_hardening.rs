use island_core::doctor::run_doctor;
use island_core::http_client::post_json_fast_with_home;
use island_core::model::RegisterProjectRequest;
use island_core::server::start_daemon;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;
use tempfile::tempdir;

#[test]
fn hook_always_fails_open_with_exit_0_when_daemon_closed_bad_stdin_or_wrong_args() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("closed-island");
    fs::create_dir_all(&home).unwrap();
    let exe = env!("CARGO_BIN_EXE_island");

    // Case 1: Daemon closed (no daemon.pid) + valid stdin -> exit 0 & fast!
    let t0 = Instant::now();
    let mut c1 = Command::new(exe)
        .args(["hook", "claude", "PreToolUse", "--agent-island-hook"])
        .env("AGENT_ISLAND_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    c1.stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"s1","hook_event_name":"PreToolUse","tool_name":"Bash"}"#)
        .unwrap();
    let st1 = c1.wait().unwrap();
    assert_eq!(st1.code(), Some(0));
    assert!(t0.elapsed().as_millis() < 500, "closed daemon hook too slow: {:?}", t0.elapsed());

    // Case 2: Garbage/corrupt JSON stdin -> exit 0!
    let mut c2 = Command::new(exe)
        .args(["hook", "claude", "Stop", "--agent-island-hook"])
        .env("AGENT_ISLAND_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    c2.stdin.take().unwrap().write_all(b"{{{ NOT VALID JSON !!!").unwrap();
    let st2 = c2.wait().unwrap();
    assert_eq!(st2.code(), Some(0));

    // Case 3: Bogus CLI arguments under `island hook ...` -> MUST STILL exit 0 (never exit 2)!
    let st3 = Command::new(exe)
        .args(["hook", "--totally-bogus-flag", "unknown-harness"])
        .env("AGENT_ISLAND_HOME", &home)
        .status()
        .unwrap();
    assert_eq!(st3.code(), Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_real_doctor_hook_roundtrip_and_uninstall_preserve_order() {
    let dir = tempdir().unwrap();
    let island_home = dir.path().join("island-home");
    let config_root = dir.path().join("fake-user-home");
    let install_bin = dir.path().join("AgentIsland").join("bin");
    let repo_dir = dir.path().join("demo-repo");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(config_root.join(".claude")).unwrap();
    fs::write(
        config_root.join(".claude/settings.json"),
        r#"{"zeta":true,"alpha":"keep","beta":42}"#,
    )
    .unwrap();

    let daemon = start_daemon(island_home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;

    post_json_fast_with_home(
        &island_home,
        port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: repo_dir.to_string_lossy().to_string(),
            name: Some("demo-repo".into()),
            desc: None,
            color: None,
            harness: Some("claude".into()),
        },
        500,
    )
    .unwrap();

    let exe = env!("CARGO_BIN_EXE_island");

    // 1. Run `island install --config-root ... --install-dir ... --no-autostart`
    let inst = Command::new(exe)
        .args([
            "install",
            "--config-root",
            &config_root.to_string_lossy(),
            "--install-dir",
            &install_bin.to_string_lossy(),
            "--no-autostart",
        ])
        .env("AGENT_ISLAND_HOME", &island_home)
        .output()
        .unwrap();
    assert!(
        inst.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&inst.stderr)
    );
    assert!(install_bin.join("island.exe").exists());
    // Codex not installed -> .codex/config.toml MUST NOT be created!
    assert!(!config_root.join(".codex").join("config.toml").exists());

    // 2. Run real `doctor` -> ACTUALLY executes `install_bin/island.exe hook claude SessionStart`
    //    and verifies daemon received the probe event!
    let rep = run_doctor(&config_root, &island_home, Some(&repo_dir));
    assert!(rep.ok, "expected real doctor pass, got: {:?}", rep.checks);
    assert_eq!(rep.checks.len(), 5);

    // 3. Uninstall restores settings.json preserving exact key order!
    let uninst = Command::new(exe)
        .args([
            "uninstall",
            "--config-root",
            &config_root.to_string_lossy(),
            "--no-autostart",
        ])
        .env("AGENT_ISLAND_HOME", &island_home)
        .output()
        .unwrap();
    assert!(uninst.status.success());

    let raw = fs::read_to_string(config_root.join(".claude/settings.json")).unwrap();
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let keys: Vec<&String> = val.as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["zeta", "alpha", "beta"]);
    assert!(!raw.contains("--agent-island-hook"));
}
