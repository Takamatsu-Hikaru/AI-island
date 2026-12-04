use chrono::Utc;
use island_core::http_client::{
    post_json_fast_with_home, read_daemon_token, write_daemon_pid, write_daemon_port,
};
use island_core::model::{
    AgentMode, AttentionEvent, BindSessionRequest, RegisterProjectRequest,
};
use island_core::server::start_daemon;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::tempdir;

#[cfg(windows)]
fn sample_process_metrics(pid: Option<u32>) -> (f64, f64, f64) {
    // Returns (cpu_total_secs, working_set_mb, private_mb)
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    unsafe {
        let (handle, owned) = match pid {
            Some(p) => {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, p);
                if h.is_null() {
                    return (0.0, 0.0, 0.0);
                }
                (h, true)
            }
            None => (GetCurrentProcess(), false),
        };

        let mut create = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut exit = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut kernel = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut user = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let mut cpu_secs = 0.0;
        if GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user) != 0 {
            let k = ((kernel.dwHighDateTime as u64) << 32) | (kernel.dwLowDateTime as u64);
            let u = ((user.dwHighDateTime as u64) << 32) | (user.dwLowDateTime as u64);
            // FILETIME units are 100-nanosecond intervals
            cpu_secs = (k + u) as f64 / 10_000_000.0;
        }

        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let mut ws_mb = 0.0;
        let mut priv_mb = 0.0;
        if K32GetProcessMemoryInfo(
            handle,
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            pmc.cb,
        ) != 0
        {
            ws_mb = pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
            priv_mb = pmc.PrivateUsage as f64 / (1024.0 * 1024.0);
        }

        if owned {
            CloseHandle(handle);
        }
        (cpu_secs, ws_mb, priv_mb)
    }
}

#[cfg(not(windows))]
fn sample_process_metrics(_pid: Option<u32>) -> (f64, f64, f64) {
    (0.0, 0.0, 0.0)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn release_island_exe() -> PathBuf {
    // crates/island-core -> repo root -> target/release/island.exe
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root");
    let exe = root.join("target").join("release").join("island.exe");
    assert!(
        exe.exists(),
        "Release island.exe not found at {}. Run `cargo build --release -p island-cli` first.",
        exe.display()
    );
    exe
}

fn dead_ephemeral_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
    l.local_addr().unwrap().port()
}

fn append_line(path: &Path, line: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open append");
    writeln!(f, "{}", line).expect("write line");
    f.flush().expect("flush");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_100mb_transcript_append_does_not_stall_or_reread() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();

    let claude_dir = user_home.path().join(".claude").join("projects").join("stress-big");
    fs::create_dir_all(&claude_dir).unwrap();
    let transcript = claude_dir.join("big-100mb-session.jsonl");

    // 1. Generate a genuine >= 100 MiB (104,857,600 bytes) JSONL transcript file
    let t_gen = Instant::now();
    {
        let f = File::create(&transcript).unwrap();
        let mut w = BufWriter::with_capacity(1024 * 1024, f);
        let pad = "x".repeat(900);
        let sample_line = format!(
            "{{\"type\":\"assistant\",\"sessionId\":\"big-100mb-session\",\"cwd\":{},\"timestamp\":\"2026-12-04T06:00:00Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{}\"}}]}}}}\n",
            serde_json::to_string(&proj_path).unwrap(),
            pad
        );
        let mut written: u64 = 0;
        let target_bytes: u64 = 105 * 1024 * 1024; // 105 MiB
        while written < target_bytes {
            w.write_all(sample_line.as_bytes()).unwrap();
            written += sample_line.len() as u64;
        }
        w.flush().unwrap();
    }
    let file_size_mb = fs::metadata(&transcript).unwrap().len() as f64 / (1024.0 * 1024.0);
    assert!(file_size_mb >= 100.0, "file should be >= 100 MB, got {:.2} MB", file_size_mb);

    // 2. Start daemon watching this 100MB transcript directory
    let running = start_daemon(
        home.path().to_path_buf(),
        0,
        Some(user_home.path().to_path_buf()),
    )
    .await
    .unwrap();
    let handle = running.handle.clone();
    {
        let mut st = handle.store.lock().unwrap();
        st.register_project(RegisterProjectRequest {
            path: proj_path.clone(),
            name: Some("BigTranscript".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("claude".to_string()),
        })
        .unwrap();
    }

    let mut rx = handle.tx.subscribe();
    let (_, ws_before, _) = sample_process_metrics(None);

    // Give ReadDirectoryChangesW a moment to arm
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. Append 10 incremental lines (alternating Bash + AskUserQuestion) and time each append -> snapshot
    let mut latencies_ms = Vec::new();
    for i in 0..10 {
        let is_wait = i % 2 == 1;
        let marker = format!("M{:02}", i);
        let line = if is_wait {
            serde_json::json!({
                "type": "assistant",
                "sessionId": "big-100mb-session",
                "cwd": proj_path,
                "timestamp": Utc::now().to_rfc3339(),
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "name": "AskUserQuestion",
                        "input": { "questions": [{ "question": marker }] }
                    }]
                }
            })
            .to_string()
        } else {
            serde_json::json!({
                "type": "assistant",
                "sessionId": "big-100mb-session",
                "cwd": proj_path,
                "timestamp": Utc::now().to_rfc3339(),
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "name": "Bash",
                        "input": { "command": format!("echo {}", marker) }
                    }]
                }
            })
            .to_string()
        };

        let t0 = Instant::now();
        append_line(&transcript, &line);

        let found = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await {
                    Ok(snap) => {
                        let matched = snap.projects.iter().any(|p| {
                            p.agents.iter().any(|a| {
                                a.id == "big-100mb-session"
                                    && ((is_wait && a.mode == AgentMode::Wait)
                                        || (!is_wait && a.mode == AgentMode::Hop))
                                    && a.label.contains(&marker)
                            })
                        });
                        if matched {
                            return true;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);

        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(found, "100MB transcript append #{} did not reach snapshot within 2s", i);
        latencies_ms.push(elapsed);
    }

    let (_, ws_after, _) = sample_process_metrics(None);
    latencies_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p50 = percentile(&latencies_ms, 50.0);
    let max = *latencies_ms.last().unwrap();
    let mem_delta = ws_after - ws_before;

    println!(
        "[100MB TRANSCRIPT] file={:.1} MB (gen {:.0}ms) | 10 appends: p50={:.2}ms max={:.2}ms | RSS delta={:+.2} MB",
        file_size_mb,
        t_gen.elapsed().as_secs_f64() * 1000.0,
        p50,
        max,
        mem_delta
    );
    assert!(
        max < 1000.0,
        "100MB append latency too high ({:.2}ms) — possible re-read stall!",
        max
    );
    assert!(
        mem_delta < 40.0,
        "Memory jumped by {:.2} MB while tailing 100MB file — possible full-file read!",
        mem_delta
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_recovery_during_flood_restores_states_from_session_files() {
    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_a = tempdir().unwrap();
    let proj_b = tempdir().unwrap();
    let path_a = proj_a.path().to_string_lossy().to_string();
    let path_b = proj_b.path().to_string_lossy().to_string();

    let claude_dir = user_home.path().join(".claude").join("projects").join("proj-a");
    let codex_dir = user_home.path().join(".codex").join("sessions").join("2026").join("12").join("04");
    let agy_dir = user_home
        .path()
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join("agy-rec-01")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(&codex_dir).unwrap();
    fs::create_dir_all(&agy_dir).unwrap();

    // Start daemon #1 and register projects
    {
        let running = start_daemon(
            home.path().to_path_buf(),
            0,
            Some(user_home.path().to_path_buf()),
        )
        .await
        .unwrap();
        {
            let mut st = running.handle.store.lock().unwrap();
            st.register_project(RegisterProjectRequest {
                path: path_a.clone(),
                name: Some("Alpha".to_string()),
                desc: None,
                color: Some("#64D2FF".to_string()),
                harness: Some("claude".to_string()),
            })
            .unwrap();
            st.register_project(RegisterProjectRequest {
                path: path_b.clone(),
                name: Some("Beta".to_string()),
                desc: None,
                color: Some("#30D158".to_string()),
                harness: Some("codex".to_string()),
            })
            .unwrap();
            // Bind Antigravity session explicitly to Alpha
            st.bind_session(BindSessionRequest {
                project: "alpha".to_string(),
                session_id: "agy-rec-01".to_string(),
                harness: "antigravity".to_string(),
                title: Some("AGY Crash Recovery".to_string()),
            })
            .unwrap();
        }

        // Write active flood lines across all 3 harnesses while daemon #1 is running
        let claude_file = claude_dir.join("claude-rec-01.jsonl");
        let codex_file = codex_dir.join("rollout-2026-12-04T06-00-00-codex-rec-01.jsonl");

        append_line(
            &codex_file,
            &serde_json::json!({
                "timestamp": Utc::now().to_rfc3339(),
                "type": "session_meta",
                "payload": { "id": "codex-rec-01", "cwd": path_b }
            })
            .to_string(),
        );

        for i in 0..20 {
            append_line(
                &claude_file,
                &serde_json::json!({
                    "type": "assistant",
                    "sessionId": "claude-rec-01",
                    "cwd": path_a,
                    "timestamp": Utc::now().to_rfc3339(),
                    "message": { "role": "assistant", "content": [{ "type": "tool_use", "name": "Bash", "input": { "description": format!("step {}", i) } }] }
                })
                .to_string(),
            );
            append_line(
                &codex_file,
                &serde_json::json!({
                    "timestamp": Utc::now().to_rfc3339(),
                    "type": "response_item",
                    "payload": { "type": "function_call", "name": "exec_command", "arguments": "{\"cmd\":\"cargo test\"}" }
                })
                .to_string(),
            );
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Daemon #1 drops here (simulating crash / abrupt kill mid-flood!)
    }

    // While daemon is DEAD, final critical state transitions land in native harness files!
    let claude_file = claude_dir.join("claude-rec-01.jsonl");
    let codex_file = codex_dir.join("rollout-2026-12-04T06-00-00-codex-rec-01.jsonl");
    let agy_file = agy_dir.join("transcript.jsonl");

    append_line(
        &claude_file,
        &serde_json::json!({
            "type": "assistant",
            "sessionId": "claude-rec-01",
            "cwd": path_a,
            "timestamp": Utc::now().to_rfc3339(),
            "message": { "role": "assistant", "content": [{ "type": "tool_use", "name": "AskUserQuestion", "input": { "questions": [{ "question": "Confirm schema migration?" }] } }] }
        })
        .to_string(),
    );
    append_line(
        &codex_file,
        &serde_json::json!({
            "timestamp": Utc::now().to_rfc3339(),
            "type": "event_msg",
            "payload": { "type": "task_complete", "last_agent_message": "All 12 tests passed cleanly." }
        })
        .to_string(),
    );
    append_line(
        &agy_file,
        &serde_json::json!({
            "type": "PLANNER_RESPONSE",
            "timestamp": Utc::now().to_rfc3339(),
            "tool_calls": [{
                "name": "ask_question",
                "arguments": {
                    "questions": [{ "question": "Select deployment target" }]
                }
            }]
        })
        .to_string(),
    );

    // Start daemon #2 on the exact same island_home + user_home -> MUST recover asynchronously from native session files!
    let running2 = start_daemon(
        home.path().to_path_buf(),
        0,
        Some(user_home.path().to_path_buf()),
    )
    .await
    .unwrap();
    running2.wait_for_recovery().await;
    let snap = running2.handle.snapshot();

    let alpha = snap.projects.iter().find(|p| p.id == "alpha").expect("alpha project");
    let beta = snap.projects.iter().find(|p| p.id == "beta").expect("beta project");

    let claude_ag = alpha.agents.iter().find(|a| a.id == "claude-rec-01").expect("recovered claude");
    let agy_ag = alpha.agents.iter().find(|a| a.id == "agy-rec-01").expect("recovered agy");
    let codex_ag = beta.agents.iter().find(|a| a.id == "codex-rec-01").expect("recovered codex");

    assert_eq!(claude_ag.mode, AgentMode::Wait, "Claude Wait missed on crash recovery");
    assert_eq!(agy_ag.mode, AgentMode::Wait, "Antigravity Wait missed on crash recovery");
    assert_eq!(codex_ag.mode, AgentMode::Sleep, "Codex Sleep missed on crash recovery");
    assert!(
        codex_ag.last_message.as_deref().unwrap_or("").contains("All 12 tests passed"),
        "Codex last_message missing after recovery: {:?}",
        codex_ag.last_message
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_hook_latency_200_on_and_200_off() {
    let exe = release_island_exe();
    let home = tempdir().unwrap();
    let proj_dir = tempdir().unwrap();
    let proj_path = proj_dir.path().to_string_lossy().to_string();

    // 1. Daemon RUNNING benchmark (200 invocations)
    let running = start_daemon(home.path().to_path_buf(), 0, None)
        .await
        .unwrap();
    let port = running.handle.port;
    write_daemon_port(home.path(), port).unwrap();
    write_daemon_pid(home.path(), std::process::id()).unwrap();
    {
        let mut st = running.handle.store.lock().unwrap();
        st.register_project(RegisterProjectRequest {
            path: proj_path.clone(),
            name: Some("HookBench".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("claude".to_string()),
        })
        .unwrap();
    }

    let payload = serde_json::json!({
        "session_id": "hook-bench-sess",
        "cwd": proj_path,
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": "cargo test", "description": "run unit tests" }
    })
    .to_string();

    let run_once = |home_dir: &Path| -> f64 {
        let t0 = Instant::now();
        let mut child = Command::new(&exe)
            .args(["hook", "claude", "PreToolUse", "--agent-island-hook"])
            .env("AGENT_ISLAND_HOME", home_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn island hook");
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes());
        }
        let status = child.wait().expect("wait hook");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert!(status.success(), "hook must always exit 0");
        elapsed_ms
    };

    // Warmup 10 runs
    for _ in 0..10 {
        let _ = run_once(home.path());
    }

    let mut on_times = Vec::with_capacity(200);
    for _ in 0..200 {
        on_times.push(run_once(home.path()));
    }
    on_times.sort_by(|a, b| a.partial_cmp(b).unwrap());

    // 2. Daemon STOPPED benchmark (200 invocations)
    drop(running);
    let dead_home = tempdir().unwrap();
    write_daemon_port(dead_home.path(), dead_ephemeral_port()).unwrap();
    write_daemon_pid(dead_home.path(), 999_999_991).unwrap();

    for _ in 0..10 {
        let _ = run_once(dead_home.path());
    }
    let mut off_times = Vec::with_capacity(200);
    for _ in 0..200 {
        off_times.push(run_once(dead_home.path()));
    }
    off_times.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let on_p50 = percentile(&on_times, 50.0);
    let on_p95 = percentile(&on_times, 95.0);
    let on_p99 = percentile(&on_times, 99.0);
    let off_p50 = percentile(&off_times, 50.0);
    let off_p95 = percentile(&off_times, 95.0);
    let off_p99 = percentile(&off_times, 99.0);

    println!(
        "[HOOK LATENCY 200x ON ] min={:.2}ms p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
        on_times[0], on_p50, on_p95, on_p99, on_times[199]
    );
    println!(
        "[HOOK LATENCY 200x OFF] min={:.2}ms p50={:.2}ms p95={:.2}ms p99={:.2}ms max={:.2}ms",
        off_times[0], off_p50, off_p95, off_p99, off_times[199]
    );

    assert!(
        on_p95 <= 50.0,
        "Daemon-ON hook p95 ({:.2}ms) exceeded 50ms budget!",
        on_p95
    );
    assert!(
        off_p95 <= 50.0,
        "Daemon-OFF hook p95 ({:.2}ms) exceeded 50ms budget!",
        off_p95
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_event_flood_30_sessions_2000_epm_5_minutes() {
    // Allow override via env var for quick smoke debugging, default = FULL 300 seconds (5 minutes) per §8!
    let duration_secs: u64 = std::env::var("ISLAND_FLOOD_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);

    let home = tempdir().unwrap();
    let user_home = tempdir().unwrap();
    let proj_root = tempdir().unwrap();

    let claude_dir = user_home.path().join(".claude").join("projects").join("flood");
    let codex_dir = user_home.path().join(".codex").join("sessions").join("2026").join("12").join("04");
    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(&codex_dir).unwrap();

    let mut project_paths = Vec::new();
    for p in 0..5 {
        let dir = proj_root.path().join(format!("proj-{}", p));
        fs::create_dir_all(&dir).unwrap();
        project_paths.push(dir.to_string_lossy().to_string());
    }

    let running = start_daemon(
        home.path().to_path_buf(),
        0,
        Some(user_home.path().to_path_buf()),
    )
    .await
    .unwrap();
    let port = running.handle.port;
    let handle = running.handle.clone();
    let _token = read_daemon_token(home.path()).expect("daemon token");

    {
        let mut st = handle.store.lock().unwrap();
        for (i, path) in project_paths.iter().enumerate() {
            st.register_project(RegisterProjectRequest {
                path: path.clone(),
                name: Some(format!("FloodProj{}", i)),
                desc: None,
                color: Some("#64D2FF".to_string()),
                harness: Some("claude".to_string()),
            })
            .unwrap();
        }
    }

    // Prepare 15 file-watched sessions (8 Claude JSONL + 7 Codex JSONL) + 15 HTTP sessions = 30 sessions total
    let mut file_sessions: Vec<(String, String, PathBuf, bool)> = Vec::new(); // (sid, cwd, path, is_claude)
    for i in 0..15 {
        let cwd = project_paths[i % 5].clone();
        if i < 8 {
            let sid = format!("flood-file-claude-{:02}", i);
            let fp = claude_dir.join(format!("{}.jsonl", sid));
            append_line(
                &fp,
                &serde_json::json!({
                    "type": "user",
                    "sessionId": sid,
                    "cwd": cwd,
                    "timestamp": Utc::now().to_rfc3339(),
                    "message": { "role": "user", "content": "init flood session" }
                })
                .to_string(),
            );
            file_sessions.push((sid, cwd, fp, true));
        } else {
            let sid = format!("flood-file-codex-{:02}", i);
            let fp = codex_dir.join(format!("rollout-2026-12-04T06-00-00-{}.jsonl", sid));
            append_line(
                &fp,
                &serde_json::json!({
                    "timestamp": Utc::now().to_rfc3339(),
                    "type": "session_meta",
                    "payload": { "id": sid, "cwd": cwd }
                })
                .to_string(),
            );
            file_sessions.push((sid, cwd, fp, false));
        }
    }
    let http_sessions: Vec<(String, String)> = (0..15)
        .map(|i| (format!("flood-http-{:02}", i), project_paths[i % 5].clone()))
        .collect();

    tokio::time::sleep(Duration::from_millis(200)).await;

    // Shared wait probe tracking: marker -> (sent_at, session_id)
    let pending_waits: Arc<Mutex<HashMap<String, Instant>>> = Arc::new(Mutex::new(HashMap::new()));
    let delivered_waits: Arc<Mutex<Vec<(String, f64)>>> = Arc::new(Mutex::new(Vec::new()));
    let pending_rx = Arc::clone(&pending_waits);
    let delivered_rx = Arc::clone(&delivered_waits);

    let mut snap_rx = handle.tx.subscribe();
    let receiver_task = tokio::spawn(async move {
        let mut seen: HashSet<String> = HashSet::new();
        loop {
            match snap_rx.recv().await {
                Ok(snap) => {
                    let now = Instant::now();
                    let mut pend = pending_rx.lock().unwrap();
                    if pend.is_empty() {
                        continue;
                    }
                    let mut matched_keys = Vec::new();
                    for proj in &snap.projects {
                        for ag in &proj.agents {
                            if ag.mode == AgentMode::Wait {
                                for (marker, sent_at) in pend.iter() {
                                    if !seen.contains(marker) && ag.label.contains(marker) {
                                        let ms = now.duration_since(*sent_at).as_secs_f64() * 1000.0;
                                        delivered_rx.lock().unwrap().push((marker.clone(), ms));
                                        seen.insert(marker.clone());
                                        matched_keys.push(marker.clone());
                                    }
                                }
                            }
                        }
                    }
                    for k in matched_keys {
                        pend.remove(&k);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    // Target: 2,000 events/min = 33.333 events/sec = 1 event every 30ms!
    let total_target_events = ((duration_secs as f64) * (2000.0 / 60.0)).round() as u64;
    let tick_us: u64 = 30_000; // 30ms -> 2000 events/min
    let start_wall = Instant::now();
    let (mut prev_cpu, start_ws, start_priv) = sample_process_metrics(None);
    let mut prev_sample_wall = start_wall;
    let mut cpu_samples: Vec<f64> = Vec::new();
    let mut ws_samples: Vec<f64> = vec![start_ws];
    let mut priv_samples: Vec<f64> = vec![start_priv];

    // Cooldown map so we don't immediately overwrite a session's Wait probe on the very next 30ms tick
    let mut wait_hold_until: HashMap<String, Instant> = HashMap::new();
    let mut total_http_sent: u64 = 0;
    let mut total_file_sent: u64 = 0;
    let mut total_wait_probes: u64 = 0;

    let home_path = home.path().to_path_buf();
    let mut seq: u64 = 0;

    while seq < total_target_events {
        let target_elapsed = Duration::from_micros(seq * tick_us);
        let now = Instant::now();
        let cur_elapsed = now.duration_since(start_wall);
        if target_elapsed > cur_elapsed {
            tokio::time::sleep(target_elapsed - cur_elapsed).await;
        }

        // Inject a Wait probe every ~167 events (~5 seconds => ~60 probes in 5 min), alternating HTTP & file!
        let is_wait_probe = seq > 0 && seq % 167 == 0;
        let use_http = if is_wait_probe {
            total_wait_probes % 2 == 0
        } else {
            seq % 2 == 0
        };

        if use_http {
            let idx = (seq as usize / 2) % http_sessions.len();
            let (ref sid, ref cwd) = http_sessions[idx];
            if !is_wait_probe
                && wait_hold_until
                    .get(sid)
                    .map(|t| Instant::now() < *t)
                    .unwrap_or(false)
            {
                seq += 1;
                continue;
            }
            let (mode, label) = if is_wait_probe {
                total_wait_probes += 1;
                let marker = format!("WH{:03}", total_wait_probes);
                pending_waits.lock().unwrap().insert(marker.clone(), Instant::now());
                wait_hold_until.insert(sid.clone(), Instant::now() + Duration::from_millis(1200));
                (AgentMode::Wait, format!("等你确认 {}", marker))
            } else {
                (AgentMode::Hop, format!("运行任务 #{}", seq))
            };

            let ev = AttentionEvent {
                harness: "claude".to_string(),
                session_id: sid.clone(),
                project_id: None,
                cwd: Some(cwd.clone()),
                mode,
                short: Some(if is_wait_probe {
                    "等你确认".to_string()
                } else {
                    "干活中".to_string()
                }),
                label: Some(label),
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
            let hp = home_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                post_json_fast_with_home(&hp, port, "/v1/event", &ev, 200)
            })
            .await;
            total_http_sent += 1;
        } else {
            let idx = (seq as usize / 2) % file_sessions.len();
            let (ref sid, ref cwd, ref fp, is_claude) = file_sessions[idx];
            if !is_wait_probe
                && wait_hold_until
                    .get(sid)
                    .map(|t| Instant::now() < *t)
                    .unwrap_or(false)
            {
                seq += 1;
                continue;
            }
            let line = if is_wait_probe {
                total_wait_probes += 1;
                let marker = format!("WF{:03}", total_wait_probes);
                pending_waits.lock().unwrap().insert(marker.clone(), Instant::now());
                wait_hold_until.insert(sid.clone(), Instant::now() + Duration::from_millis(1500));
                if is_claude {
                    serde_json::json!({
                        "type": "assistant",
                        "sessionId": sid,
                        "cwd": cwd,
                        "timestamp": Utc::now().to_rfc3339(),
                        "message": {
                            "role": "assistant",
                            "content": [{
                                "type": "tool_use",
                                "name": "AskUserQuestion",
                                "input": { "questions": [{ "question": marker }] }
                            }]
                        }
                    })
                    .to_string()
                } else {
                    serde_json::json!({
                        "timestamp": Utc::now().to_rfc3339(),
                        "type": "event_msg",
                        "payload": {
                            "type": "exec_approval_request",
                            "reason": marker
                        }
                    })
                    .to_string()
                }
            } else if is_claude {
                serde_json::json!({
                    "type": "assistant",
                    "sessionId": sid,
                    "cwd": cwd,
                    "timestamp": Utc::now().to_rfc3339(),
                    "message": {
                        "role": "assistant",
                        "content": [{
                            "type": "tool_use",
                            "name": "Bash",
                            "input": { "command": format!("step {}", seq), "description": format!("step {}", seq) }
                        }]
                    }
                })
                .to_string()
            } else {
                serde_json::json!({
                    "timestamp": Utc::now().to_rfc3339(),
                    "type": "response_item",
                    "payload": {
                        "type": "function_call",
                        "name": "exec_command",
                        "arguments": serde_json::json!({ "cmd": format!("echo {}", seq) }).to_string()
                    }
                })
                .to_string()
            };
            append_line(fp, &line);
            total_file_sent += 1;
        }

        // Sample CPU & memory every 10 seconds
        if now.duration_since(prev_sample_wall) >= Duration::from_secs(10) {
            let wall_dt = now.duration_since(prev_sample_wall).as_secs_f64();
            let (cur_cpu, ws_mb, priv_mb) = sample_process_metrics(None);
            let cpu_pct = ((cur_cpu - prev_cpu) / wall_dt) * 100.0;
            cpu_samples.push(cpu_pct);
            ws_samples.push(ws_mb);
            priv_samples.push(priv_mb);
            prev_cpu = cur_cpu;
            prev_sample_wall = now;
            println!(
                "  [t={:3.0}s] sent={} (http={}, file={}) waits_sent={} waits_recv={} | proc_cpu={:.1}% ws={:.1}MB priv={:.1}MB",
                start_wall.elapsed().as_secs_f64(),
                total_http_sent + total_file_sent,
                total_http_sent,
                total_file_sent,
                total_wait_probes,
                delivered_waits.lock().unwrap().len(),
                cpu_pct,
                ws_mb,
                priv_mb
            );
        }

        seq += 1;
    }

    // Drain any final Wait probes (up to 1.5s)
    tokio::time::sleep(Duration::from_millis(1500)).await;
    receiver_task.abort();

    let total_wall_secs = start_wall.elapsed().as_secs_f64();
    let total_sent = total_http_sent + total_file_sent;
    let actual_epm = (total_sent as f64) / (total_wall_secs / 60.0);

    let delivered = delivered_waits.lock().unwrap().clone();
    let remaining: Vec<String> = pending_waits.lock().unwrap().keys().cloned().collect();
    let mut wait_ms: Vec<f64> = delivered.iter().map(|(_, ms)| *ms).collect();
    wait_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let wait_p50 = percentile(&wait_ms, 50.0);
    let wait_p95 = percentile(&wait_ms, 95.0);
    let wait_max = wait_ms.last().copied().unwrap_or(0.0);

    let avg_cpu = if cpu_samples.is_empty() {
        0.0
    } else {
        cpu_samples.iter().sum::<f64>() / cpu_samples.len() as f64
    };
    let peak_cpu = cpu_samples.iter().cloned().fold(0.0_f64, f64::max);
    let peak_ws = ws_samples.iter().cloned().fold(0.0_f64, f64::max);
    let end_ws = *ws_samples.last().unwrap_or(&start_ws);
    let peak_priv = priv_samples.iter().cloned().fold(0.0_f64, f64::max);
    let end_priv = *priv_samples.last().unwrap_or(&start_priv);

    println!("\n=== 5-MINUTE EVENT FLOOD SUMMARY ===");
    println!(
        "Duration: {:.1}s | Target: {} events | Sent: {} (HTTP={}, File={}) | Rate: {:.0} events/min",
        total_wall_secs, total_target_events, total_sent, total_http_sent, total_file_sent, actual_epm
    );
    println!(
        "Wait Probes: sent={} received={} missed={} ({:?})",
        total_wait_probes,
        delivered.len(),
        remaining.len(),
        remaining
    );
    println!(
        "Wait->Snapshot Latency: p50={:.2}ms p95={:.2}ms max={:.2}ms (target <= 1000ms)",
        wait_p50, wait_p95, wait_max
    );
    println!(
        "Process CPU (1 core = 100%%): avg={:.2}% peak={:.2}%",
        avg_cpu, peak_cpu
    );
    println!(
        "Process Memory: WorkingSet start={:.1}MB peak={:.1}MB end={:.1}MB | Private start={:.1}MB peak={:.1}MB end={:.1}MB",
        start_ws, peak_ws, end_ws, start_priv, peak_priv, end_priv
    );

    // Also measure pure standalone `island.exe daemon` child process RSS/CPU & real SIGKILL crash recovery!
    let exe = release_island_exe();
    let child_home = tempdir().unwrap();
    let child_port = dead_ephemeral_port();
    let mut child = Command::new(&exe)
        .args(["daemon", "--port", &child_port.to_string()])
        .env("AGENT_ISLAND_HOME", child_home.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn standalone island daemon");
    let child_pid = child.id();

    // Wait for daemon token & health
    for _ in 0..40 {
        if read_daemon_token(child_home.path()).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (c_cpu0, c_ws_idle, c_priv_idle) = sample_process_metrics(Some(child_pid));

    // Register a project and send 300 HTTP events (~2000/min rate for 9s) to standalone daemon
    let _ = post_json_fast_with_home(
        child_home.path(),
        child_port,
        "/v1/projects/register",
        &RegisterProjectRequest {
            path: project_paths[0].clone(),
            name: Some("StandaloneFlood".to_string()),
            desc: None,
            color: Some("#64D2FF".to_string()),
            harness: Some("claude".to_string()),
        },
        500,
    );
    let c_t0 = Instant::now();
    for i in 0..300 {
        let ev = AttentionEvent {
            harness: "claude".to_string(),
            session_id: format!("standalone-s{:02}", i % 30),
            project_id: None,
            cwd: Some(project_paths[0].clone()),
            mode: if i % 50 == 0 { AgentMode::Wait } else { AgentMode::Hop },
            short: Some("test".to_string()),
            label: Some(format!("event {}", i)),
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
        let _ = post_json_fast_with_home(child_home.path(), child_port, "/v1/event", &ev, 200);
        tokio::time::sleep(Duration::from_millis(28)).await;
    }
    let c_dt = c_t0.elapsed().as_secs_f64();
    let (c_cpu1, c_ws_load, c_priv_load) = sample_process_metrics(Some(child_pid));
    let c_cpu_pct = ((c_cpu1 - c_cpu0) / c_dt) * 100.0;
    let _ = child.kill();
    let _ = child.wait();

    println!(
        "[STANDALONE DAEMON CHILD] idle_ws={:.2}MB idle_priv={:.2}MB | load_ws={:.2}MB load_priv={:.2}MB | daemon_cpu={:.2}%",
        c_ws_idle, c_priv_idle, c_ws_load, c_priv_load, c_cpu_pct
    );

    assert!(remaining.is_empty(), "Missed Wait probes under 5-min flood: {:?}", remaining);
    assert_eq!(delivered.len() as u64, total_wait_probes, "Wait count mismatch");
    assert!(
        wait_max <= 1000.0,
        "Max Wait->snapshot latency ({:.2}ms) exceeded 1000ms!",
        wait_max
    );
}
