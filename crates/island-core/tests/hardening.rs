use island_core::doctor::run_doctor;
use island_core::http_client::{post_json_with_token, read_daemon_token};
use island_core::installer::{
    generate_scheduled_task_xml, install_binaries, install_claude_hooks, install_codex_notify,
};
use island_core::server::start_daemon;
use island_core::single_instance::SingleInstanceGuard;
use serde_json::json;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use tempfile::tempdir;

fn raw_http_status(port: u16, raw_req: &str) -> u16 {
    let mut s = TcpStream::connect(format!("127.0.0.1:{}", port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    s.write_all(raw_req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    resp.lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_security_rejects_origin_bad_host_and_missing_or_wrong_token() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let daemon = start_daemon(home.clone(), 0, None).await.unwrap();
    let port = daemon.handle.port;
    let token = read_daemon_token(&home).expect("token file must be generated on first start");
    assert!(token.len() >= 32);

    // 1. Valid GET /health without Origin and with exact 127.0.0.1:<port> Host -> 200
    let ok_get = raw_http_status(
        port,
        &format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", port),
    );
    assert_eq!(ok_get, 200);

    // 2. Valid GET /health with localhost:<port> Host -> 200
    let ok_lh = raw_http_status(
        port,
        &format!("GET /health HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\n\r\n", port),
    );
    assert_eq!(ok_lh, 200);

    // 3. ANY request with Origin header -> 403 Forbidden (even GET /health!)
    let origin_blocked = raw_http_status(
        port,
        &format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
            port
        ),
    );
    assert_eq!(origin_blocked, 403);

    // 4. Spoofed Host header (DNS rebinding) -> 403 Forbidden
    let bad_host = raw_http_status(
        port,
        &format!(
            "GET /health HTTP/1.1\r\nHost: evil.attacker.com:{}\r\nConnection: close\r\n\r\n",
            port
        ),
    );
    assert_eq!(bad_host, 403);

    // 5. Write request WITHOUT X-Island-Token -> 401 Unauthorized
    let no_token = post_json_with_token(port, "/v1/show", &json!({}), None, 400);
    assert!(no_token.is_err());
    assert!(no_token.unwrap_err().contains("401"));

    // 6. Write request with WRONG X-Island-Token -> 401 Unauthorized
    let wrong_token = post_json_with_token(port, "/v1/show", &json!({}), Some("wrong-token"), 400);
    assert!(wrong_token.is_err());
    assert!(wrong_token.unwrap_err().contains("401"));

    // 7. Write request with VALID X-Island-Token -> 200 OK
    let valid = post_json_with_token(port, "/v1/show", &json!({}), Some(&token), 400);
    assert!(valid.is_ok(), "expected 200 with valid token, got {:?}", valid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_does_not_fall_back_to_random_port_when_fixed_port_is_busy() {
    let dir1 = tempdir().unwrap();
    let dir2 = tempdir().unwrap();

    // First daemon takes an OS-assigned port, then we try to bind a SECOND daemon strictly to that SAME non-zero port!
    let d1 = start_daemon(dir1.path().to_path_buf(), 0, None).await.unwrap();
    let busy_port = d1.handle.port;

    let d2 = start_daemon(dir2.path().to_path_buf(), busy_port, None).await;
    assert!(
        d2.is_err(),
        "daemon must NOT silently fall back to a random port when preferred_port != 0 is busy!"
    );
}

#[test]
fn single_instance_named_mutex_blocks_second_owner_until_first_drops() {
    let unique = format!("Local\\AgentIslandTest_{}", uuid::Uuid::new_v4().simple());
    let first = SingleInstanceGuard::try_acquire(&unique).unwrap();
    assert!(first.is_some(), "first acquisition should succeed");

    let second = SingleInstanceGuard::try_acquire(&unique).unwrap();
    assert!(second.is_none(), "second concurrent acquisition must return None");

    drop(first);

    let third = SingleInstanceGuard::try_acquire(&unique).unwrap();
    assert!(third.is_some(), "acquisition after first drop should succeed");
}

#[test]
fn atomic_binary_install_scheduled_task_xml_and_doctor_skips_missing_codex() {
    let dir = tempdir().unwrap();
    let src_dir = dir.path().join("build");
    let bin_dir = dir.path().join("AgentIsland").join("bin");
    fs::create_dir_all(&src_dir).unwrap();
    let fake_cli = src_dir.join("island.exe");
    let fake_desktop = src_dir.join("agent-island-desktop.exe");
    fs::write(&fake_cli, b"cli-v1").unwrap();
    fs::write(&fake_desktop, b"desktop-v1").unwrap();

    let (cli_dst, desk_dst) = install_binaries(&fake_cli, &bin_dir).unwrap();
    assert_eq!(cli_dst, bin_dir.join("island.exe"));
    assert_eq!(desk_dst, Some(bin_dir.join("agent-island-desktop.exe")));
    assert_eq!(fs::read(&cli_dst).unwrap(), b"cli-v1");

    // Atomic update replaces cleanly
    fs::write(&fake_cli, b"cli-v2").unwrap();
    install_binaries(&fake_cli, &bin_dir).unwrap();
    assert_eq!(fs::read(&cli_dst).unwrap(), b"cli-v2");

    // Scheduled task XML contains logon trigger with delay and 1m / 3x crash restart
    let xml = generate_scheduled_task_xml(&bin_dir.join("agent-island-desktop.exe"));
    assert!(xml.contains("<LogonTrigger>"));
    assert!(xml.contains("<Delay>PT5S</Delay>"));
    assert!(xml.contains("<Interval>PT1M</Interval>"));
    assert!(xml.contains("<Count>3</Count>"));
    assert!(xml.contains("agent-island-desktop.exe"));

    // Doctor skips Codex cleanly when .codex is absent AND does not create .codex/config.toml
    let cfg_root = dir.path().join("user-home");
    let island_home = dir.path().join("island-home");
    fs::create_dir_all(&cfg_root).unwrap();
    install_claude_hooks(&cfg_root, &island_home, &cli_dst).unwrap();
    assert!(install_codex_notify(&cfg_root, &island_home, &cli_dst).unwrap().is_none());
    assert!(!cfg_root.join(".codex").exists());

    let rep = run_doctor(&cfg_root, &island_home, None);
    let codex_check = rep.checks.iter().find(|c| c.name == "codex_notify").unwrap();
    assert!(codex_check.ok, "missing Codex must be skipped, not fail");
    assert!(!cfg_root.join(".codex").exists());
}
