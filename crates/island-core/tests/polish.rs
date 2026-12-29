use chrono::{Duration, Utc};
use island_core::adapters::codex::find_latest_rollout_session_for_cwd;
use island_core::installer::{
    extract_codex_notify_exe, install_codex_notify, uninstall_codex_notify,
};
use island_core::model::*;
use island_core::server::start_daemon;
use island_core::store::IslandStore;
use serde_json::json;
use std::{fs, path::Path};
use tempfile::tempdir;

fn fixture(root: &Path) -> IslandStore {
    fs::write(root.join("quiet-dirs.json"), r#"{"demo":["judgments"]}"#).unwrap();
    let mut store = IslandStore::load(root.into(), 0).unwrap();
    for name in ["demo", "other"] {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        store
            .register_project(serde_json::from_value(json!({"path":path,"name":name})).unwrap())
            .unwrap();
    }
    store
}

fn event(root: &Path, sid: &str, mode: AgentMode) -> AttentionEvent {
    serde_json::from_value(json!({"harness":"codex","source":"hook","mode":mode,
        "session_id":sid,"cwd":root.join("demo")}))
    .unwrap()
}

fn bind(store: &mut IslandStore, sid: &str) -> BindSessionResult {
    store
        .bind_session(BindSessionRequest {
            project: "demo".into(),
            session_id: sid.into(),
            harness: "codex".into(),
            title: None,
        })
        .unwrap()
}

#[test]
fn quiet_is_local_exact_and_revocable() {
    let root = tempdir().unwrap();
    let mut store = fixture(root.path());
    let mut e = event(root.path(), "batch", AgentMode::Sleep);
    e.cwd = Some(
        root.path()
            .join("demo/Preflight/JUDGMENTS/job")
            .to_string_lossy()
            .into(),
    );
    for i in 0..243 {
        e.session_id = format!("child-{i}");
        if i == 0 {
            e.harness = "claude".into()
        } else {
            e.harness = "codex".into()
        }
        assert!(!store.apply_event(e.clone()));
    }
    assert!(store
        .snapshot(Utc::now(), true)
        .projects
        .iter()
        .all(|p| p.agents.is_empty()));
    e.mode = AgentMode::Wait;
    let old = e.clone();
    assert!(store.apply_event(e.clone()));
    let snap = store.snapshot(Utc::now(), true);
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.alert.unwrap().session_id, e.session_id);
    e.timestamp -= Duration::seconds(5);
    e.mode = AgentMode::Sleep;
    assert!(!store.apply_event(e.clone()));
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0].mode,
        AgentMode::Wait
    );
    e.timestamp = Utc::now();
    assert!(store.apply_event(e.clone()));
    let snap = store.snapshot(Utc::now(), true);
    assert!(snap.alert.is_none() && snap.projects[0].agents.is_empty());
    let bound = bind(&mut store, &e.session_id);
    assert!(bound.promoted);
    assert_eq!(bound.binding, bind(&mut store, &e.session_id).binding);
    assert_eq!(store.snapshot(Utc::now(), true).projects[0].agents.len(), 1);
    let mut report = old;
    report.session_id = "report".into();
    report.source = Some("cli".into());
    report.mode = AgentMode::Think;
    assert!(store.apply_event(report));
    for dir in ["demo/prejudgments", "other/judgments"] {
        let mut normal = event(root.path(), dir, AgentMode::Think);
        normal.cwd = Some(root.path().join(dir).to_string_lossy().into());
        assert!(store.apply_event(normal));
    }
    assert_eq!(
        store
            .snapshot(Utc::now(), true)
            .projects
            .iter()
            .map(|p| p.agents.len())
            .sum::<usize>(),
        4
    );
}

#[test]
fn child_wait_is_actionable_and_completion_preserves_parent() {
    let tmp = tempdir().unwrap();
    let mut store = fixture(tmp.path());
    store.apply_event(event(tmp.path(), "parent", AgentMode::Think));
    let mut child = event(tmp.path(), "child", AgentMode::Wait);
    child.parent_session_id = Some("parent".into());
    child.is_executor = true;
    assert!(store.apply_event(child.clone()));
    let snap = store.snapshot(Utc::now(), true);
    assert_eq!(snap.projects[0].score, 0);
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.alert.unwrap().session_id, "parent");
    child.mode = AgentMode::Sleep;
    child.parent_session_id = None;
    child.is_executor = false;
    store.apply_event(child);
    let snap = store.snapshot(Utc::now(), true);
    assert!(snap.alert.is_none());
    assert_eq!(snap.projects[0].agents[0].mode, AgentMode::Think);
    assert!(snap.projects[0].agents[0].subs.is_empty());
    let mut orphan = event(tmp.path(), "no-parent", AgentMode::Wait);
    orphan.is_executor = true;
    assert!(store.apply_event(orphan.clone()));
    assert_eq!(
        store.snapshot(Utc::now(), true).projects[0].agents[0].id,
        "no-parent"
    );
    orphan.mode = AgentMode::Sleep;
    store.apply_event(orphan);
    assert_eq!(store.snapshot(Utc::now(), true).projects[0].agents.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn done_expires_while_idle_without_expiring_a_wait() {
    let root = tempdir().unwrap();
    drop(fixture(root.path()));
    let daemon = start_daemon(root.path().into(), 0, None).await.unwrap();
    let mut updates = daemon.handle.tx.subscribe();
    {
        let mut store = daemon.handle.store.lock().unwrap();
        let mut completed = event(root.path(), "done", AgentMode::Sleep);
        completed.timestamp = Utc::now() - Duration::hours(2) + Duration::milliseconds(700);
        store.apply_event(completed);
        let mut waiting = event(root.path(), "waiting", AgentMode::Wait);
        waiting.timestamp = Utc::now() - Duration::hours(3);
        store.apply_event(waiting);
        assert_eq!(store.snapshot(Utc::now(), true).projects[0].agents.len(), 2);
    }
    let retired = tokio::time::timeout(std::time::Duration::from_secs(4), updates.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retired.projects[0].agents.len(), 1);
    assert_eq!(retired.projects[0].agents[0].id, "waiting");
    let mut store = daemon.handle.store.lock().unwrap();
    store.apply_event(event(root.path(), "done", AgentMode::Think));
    assert_eq!(store.snapshot(Utc::now(), true).projects[0].agents.len(), 2);
}

#[test]
fn nested_desktop_notify_is_idempotent_and_uninstall_preserves_outer_handler() {
    let root = tempdir().unwrap();
    let home = root.path().join("island-home");
    let exe = root.path().join("island.exe");
    let desktop = root.path().join("codex-computer-use.exe");
    fs::write(&desktop, "").unwrap();
    let config = root.path().join(".codex/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    let inner = json!([exe, "hook", "codex", "--agent-island-hook"]).to_string();
    let raw = format!(
        "notify = {}\nmodel = \"keep-me\"\n",
        json!([desktop, "turn-ended", "--previous-notify", inner])
    );
    fs::write(&config, &raw).unwrap();
    assert_eq!(extract_codex_notify_exe(root.path()), Some(exe.clone()));
    for _ in 0..2 {
        install_codex_notify(root.path(), &home, &exe).unwrap();
    }
    assert_eq!(fs::read_to_string(&config).unwrap(), raw);
    assert!(!home.join("codex-notify-chain.json").exists());
    assert!(uninstall_codex_notify(root.path(), &home).unwrap());
    let left = fs::read_to_string(config).unwrap();
    assert!(
        left.contains("codex-computer-use.exe")
            && left.contains("keep-me")
            && !left.contains("previous-notify")
    );
}

#[test]
fn no_guess_between_two_same_directory_threads() {
    let root = tempdir().unwrap();
    let path = root.path();
    for id in ["thread-one", "thread-two"] {
        fs::write(
            path.join(format!("rollout-{id}.jsonl")),
            json!({"type":"session_meta","payload":{"id":id,"cwd":path}}).to_string(),
        )
        .unwrap();
    }
    assert!(find_latest_rollout_session_for_cwd(path, &path.to_string_lossy()).is_none());
}

#[test]
fn a_late_parent_id_does_not_leave_a_stuck_request() {
    let root = tempdir().unwrap();
    let mut store = fixture(root.path());
    store.apply_event(event(root.path(), "main", AgentMode::Think));
    store.apply_event(event(root.path(), "worker", AgentMode::Wait));
    assert_eq!(store.snapshot(Utc::now(), true).projects[0].agents.len(), 2);
    let mut done = event(root.path(), "worker", AgentMode::Sleep);
    done.parent_session_id = Some("main".into());
    done.subagent_done = true;
    store.apply_event(done);
    let snap = store.snapshot(Utc::now(), true);
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.projects[0].agents[0].mode, AgentMode::Think);
    assert!(snap.alert.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_header_after_notify_retracts_only_an_unbound_executor() {
    let root = tempdir().unwrap();
    let user = tempdir().unwrap();
    let dir = user.path().join(".codex/sessions/2026/12/29");
    fs::create_dir_all(&dir).unwrap();
    drop(fixture(root.path()));
    let daemon = start_daemon(root.path().into(), 0, Some(user.path().into()))
        .await
        .unwrap();
    daemon.wait_for_recovery().await;
    {
        let mut store = daemon.handle.store.lock().unwrap();
        bind(&mut store, "bound");
        for sid in ["bound", "batch"] {
            store.apply_event(event(root.path(), sid, AgentMode::Sleep));
        }
    }
    assert_eq!(daemon.handle.snapshot().projects[0].agents.len(), 2);
    let mut rx = daemon.handle.tx.subscribe();
    for sid in ["bound", "batch"] {
        let header = json!({"type":"session_meta","payload":{"id":sid,"cwd":root.path().join("demo"),"originator":"Codex Desktop","source":"exec"}});
        fs::write(
            dir.join(format!("rollout-test-{sid}.jsonl")),
            format!("{header}\n"),
        )
        .unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while rx.recv().await.unwrap().projects[0].agents.len() != 1 {}
    })
    .await
    .unwrap();
    let mut store = daemon.handle.store.lock().unwrap();
    store.apply_event(event(root.path(), "batch", AgentMode::Sleep));
    let snap = store.snapshot(Utc::now(), true);
    assert_eq!(snap.projects[0].agents.len(), 1);
    assert_eq!(snap.projects[0].agents[0].id, "bound");
}
