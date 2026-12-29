use std::process::Command;
use tempfile::tempdir;

#[test]
fn cli_bind_projects_sessions_report_title_and_unbind_roundtrip() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("island-home");
    std::fs::create_dir_all(&home).unwrap();
    // Write a dead ephemeral port so CLI offline test NEVER touches 127.0.0.1:19876
    let dead_port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    std::fs::write(home.join("daemon.port"), dead_port.to_string()).unwrap();

    let repo = dir.path().join("alpha-repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("README.md"), "# 账单后台\n").unwrap();

    let exe = env!("CARGO_BIN_EXE_island");

    // 1. Bind via CLAUDE_CODE_SESSION_ID auto-detection
    let out = Command::new(exe)
        .args([
            "bind",
            &repo.to_string_lossy(),
            "--title",
            "排查账单对账",
            "--json",
        ])
        .env("AGENT_ISLAND_HOME", &home)
        .env("CLAUDE_CODE_SESSION_ID", "claude-auto-1")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_SESSION_ID")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["binding"]["session_id"], "claude-auto-1");
    assert_eq!(v["binding"]["harness"], "claude");
    assert_eq!(v["binding"]["title"], "排查账单对账");

    // 2. Bind via ANTIGRAVITY_CONVERSATION_ID auto-detection
    let out_agy = Command::new(exe)
        .args([
            "bind",
            "alpha-repo",
            "--title",
            "写集成测试",
            "--json",
        ])
        .env("AGENT_ISLAND_HOME", &home)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_SESSION_ID")
        .env("ANTIGRAVITY_CONVERSATION_ID", "agy-conv-2")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_SESSION_ID")
        .output()
        .unwrap();
    assert!(
        out_agy.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_agy.stderr)
    );
    let vag: serde_json::Value = serde_json::from_slice(&out_agy.stdout).unwrap();
    assert_eq!(vag["binding"]["session_id"], "agy-conv-2");
    assert_eq!(vag["binding"]["harness"], "antigravity");

    // 3. List projects
    let projs = Command::new(exe)
        .args(["projects", "--json"])
        .env("AGENT_ISLAND_HOME", &home)
        .output()
        .unwrap();
    assert!(projs.status.success());
    let pv: serde_json::Value = serde_json::from_slice(&projs.stdout).unwrap();
    assert_eq!(pv.as_array().unwrap().len(), 1);
    assert_eq!(pv[0]["desc"], "账单后台");

    // 4. Report --title updates title
    let upd = Command::new(exe)
        .args([
            "report",
            "--title",
            "已完成对账",
            "--session",
            "claude-auto-1",
            "--harness",
            "claude",
        ])
        .env("AGENT_ISLAND_HOME", &home)
        .output()
        .unwrap();
    assert!(
        upd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let uv: serde_json::Value = serde_json::from_slice(&upd.stdout).unwrap();
    assert_eq!(uv["updated"], true);

    // 5. Unbind via env auto-detection
    let unb = Command::new(exe)
        .args(["unbind", "--json"])
        .env("AGENT_ISLAND_HOME", &home)
        .env("CLAUDE_CODE_SESSION_ID", "claude-auto-1")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CODEX_SESSION_ID")
        .output()
        .unwrap();
    assert!(unb.status.success());
    let unbv: serde_json::Value = serde_json::from_slice(&unb.stdout).unwrap();
    assert_eq!(unbv["removed"], true);
}
