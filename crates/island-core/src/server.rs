use crate::adapters::herdr_orca;
use crate::feed::SnapshotFeed;
use crate::http_client::{ensure_daemon_token, write_daemon_pid, write_daemon_port, TOKEN_HEADER_NAME};
use crate::model::*;
use crate::pid_watch::ProcessExitWatcher;
use crate::store::IslandStore;
use crate::watcher::SessionWatcher;
use crate::win_jump::jump_to_session;
use anyhow::Result;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tracing::info;

pub const DOCTOR_PROBE_SESSION_ID: &str = "__island_doctor_probe__";

#[derive(Debug, Clone)]
pub struct DoctorProbeRecord {
    pub cwd: Option<String>,
    pub matched_project_id: Option<String>,
    pub received_at: chrono::DateTime<Utc>,
}

#[derive(Clone, Copy)]
pub enum WindowAction {
    SecondInstance,
    Hide,
    Show,
}

#[derive(Clone)]
pub struct DaemonHandle {
    pub store: Arc<Mutex<IslandStore>>,
    pub tx: SnapshotFeed,
    pub show_tx: broadcast::Sender<WindowAction>,
    pub pid_watcher: Arc<ProcessExitWatcher>,
    pub last_probe: Arc<Mutex<Option<DoctorProbeRecord>>>,
    pub auth_token: String,
    pub port: u16,
    pub started_at: chrono::DateTime<Utc>,
    pub user_home: Option<PathBuf>,
}

impl DaemonHandle {
    pub fn snapshot(&self) -> IslandSnapshot {
        let mut guard = self.store.lock().unwrap();
        guard.snapshot(Utc::now(), true)
    }

    pub fn broadcast_now(&self) {
        self.tx.publish();
    }
}

pub struct RunningDaemon {
    pub handle: DaemonHandle,
    _watcher: Option<SessionWatcher>,
    recovery_done: Arc<std::sync::atomic::AtomicBool>,
    recovery_notify: Arc<tokio::sync::Notify>,
}

impl RunningDaemon {
    /// Wait until background startup recovery from native harness session files has finished.
    pub async fn wait_for_recovery(&self) {
        if self.recovery_done.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        self.recovery_notify.notified().await;
    }
}

/// Start the embedded local HTTP daemon + event-driven filesystem watcher.
/// Binds strictly to 127.0.0.1.
/// - If `preferred_port == 0`, OS assigns a free ephemeral port (ideal for isolated tests).
/// - If `preferred_port != 0`, binds strictly to that port and returns an error if busy (no silent random-port fallback!).
pub async fn start_daemon(
    home: PathBuf,
    preferred_port: u16,
    watch_user_home: Option<PathBuf>,
) -> Result<RunningDaemon> {
    let bind_addr = SocketAddr::from(([127, 0, 0, 1], preferred_port));
    let listener = TcpListener::bind(bind_addr).await?;
    let actual_port = listener.local_addr()?.port();
    let auth_token = ensure_daemon_token(&home)?;
    write_daemon_port(&home, actual_port)?;
    write_daemon_pid(&home, std::process::id())?;

    let store_inner = IslandStore::load(home.clone(), actual_port)?;
    let store = Arc::new(Mutex::new(store_inner));
    let tx = SnapshotFeed::new(store.clone());
    let (show_tx, _show_rx) = broadcast::channel::<WindowAction>(16);
    let last_probe = Arc::new(Mutex::new(None));

    // Event-driven Windows OS process-exit watcher (RegisterWaitForSingleObject; zero 60s polling timers!)
    let (pid_watcher_raw, mut pid_exit_rx) = ProcessExitWatcher::new();
    let pid_watcher = Arc::new(pid_watcher_raw);

    let watcher = SessionWatcher::start(
        Arc::clone(&store),
        tx.clone(),
        Arc::clone(&pid_watcher),
        home,
        watch_user_home.clone(),
    )
    .ok();

    let handle = DaemonHandle {
        store: Arc::clone(&store),
        tx: tx.clone(),
        show_tx,
        pid_watcher: Arc::clone(&pid_watcher),
        last_probe,
        auth_token,
        port: actual_port,
        started_at: Utc::now(),
        user_home: watch_user_home.clone(),
    };

    // One cancellable wake-up for the nearest completion, even on a quiet desktop.
    let mut deadlines = store.lock().unwrap().expiry_changes();
    let expiry_handle = handle.clone();
    tokio::spawn(async move {
        loop {
            let next = *deadlines.borrow_and_update();
            if let Some(at) = next {
                let delay = (at - Utc::now()).to_std().unwrap_or_default();
                tokio::select! {
                    _ = tokio::time::sleep(delay) => expiry_handle.broadcast_now(),
                    changed = deadlines.changed() => if changed.is_err() { break; },
                }
            } else if deadlines.changed().await.is_err() {
                break;
            }
        }
    });

    // React instantaneously to OS process exit notifications (event-driven, zero polling!)
    let exit_handle = handle.clone();
    tokio::spawn(async move {
        while let Some(exited_pid) = pid_exit_rx.recv().await {
            let changed = {
                let mut guard = exit_handle.store.lock().unwrap();
                guard.handle_pid_exit(exited_pid, Utc::now())
            };
            if changed {
                exit_handle.broadcast_now();
            }
        }
    });

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/state", get(state_handler))
        .route("/v1/show", post(show_instance_handler))
        .route("/v1/window/{action}", post(window_handler))
        .route("/v1/event", post(ingest_event_handler))
        .route("/v1/doctor/probe", post(doctor_probe_handler))
        .route("/v1/doctor/probe-status", get(doctor_probe_status_handler))
        .route("/v1/adapter/herdr", post(ingest_herdr_handler))
        .route("/v1/adapter/orca", post(ingest_orca_handler))
        .route("/v1/join", post(set_join_handler))
        .route("/v1/projects", get(list_projects_handler))
        .route("/v1/projects/register", post(register_project_handler))
        .route("/v1/projects/{id}", patch(patch_project_handler))
        .route("/v1/projects/{id}", delete(delete_project_handler))
        .route("/v1/sessions", get(list_sessions_handler))
        .route("/v1/bind", post(bind_session_handler))
        .route("/v1/unbind", post(unbind_session_handler))
        .route("/v1/sessions/title", post(update_session_title_handler))
        .route("/v1/todos", get(list_todos_handler).post(add_todo_handler))
        .route("/v1/todos/{id}", patch(patch_todo_handler).delete(delete_todo_handler))
        .route("/v1/jump/{id}", post(jump_project_handler))
        .layer(middleware::from_fn_with_state(handle.clone(), security_middleware))
        .with_state(handle.clone());

    info!("agent-island daemon listening on 127.0.0.1:{}", actual_port);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("daemon HTTP server stopped: {}", e);
        }
    });

    // Run native harness session recovery asynchronously in the background so `/health`
    // responds in <1s (typically <50ms) and logon startup is never blocked!
    let recovery_done = Arc::new(std::sync::atomic::AtomicBool::new(watch_user_home.is_none()));
    let recovery_notify = Arc::new(tokio::sync::Notify::new());
    if let Some(uh) = watch_user_home {
        let rec_handle = handle.clone();
        let done_flag = Arc::clone(&recovery_done);
        let done_notify = Arc::clone(&recovery_notify);
        tokio::spawn(async move {
            let scan_home = uh.clone();
            let events = tokio::task::spawn_blocking(move || {
                crate::store::collect_recovery_events(&scan_home)
            })
            .await
            .unwrap_or_default();
            let mut recovered = {
                let mut guard = rec_handle.store.lock().unwrap();
                guard.apply_recovered_events(events, Utc::now())
            };
            // Bound conversations the recent-file scan missed (e.g. finished Antigravity
            // conversations): read each one's own native file, same "current" rules apply.
            let missing = rec_handle.store.lock().unwrap().missing_bound_sessions();
            if !missing.is_empty() {
                let bound_events = tokio::task::spawn_blocking(move || {
                    missing
                        .iter()
                        .flat_map(|(h, sid)| {
                            crate::store::hydrate_session_from_native_files(&uh, h, sid)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap_or_default();
                if !bound_events.is_empty() {
                    let mut guard = rec_handle.store.lock().unwrap();
                    recovered += guard.apply_recovered_events(bound_events, Utc::now());
                }
            }
            done_flag.store(true, std::sync::atomic::Ordering::Release);
            done_notify.notify_waiters();
            if recovered > 0 {
                info!("background recovery applied {} events from native session files", recovered);
                rec_handle.broadcast_now();
            }
        });
    }

    Ok(RunningDaemon {
        handle,
        _watcher: watcher,
        recovery_done,
        recovery_notify,
    })
}

/// Strict localhost security middleware (§4.4):
/// 1. Reject ANY request with an `Origin` header (prevents cross-origin browser CSRF).
/// 2. Require `Host` header to be `127.0.0.1:<port>` or `localhost:<port>` (prevents DNS rebinding).
/// 3. Require valid `X-Island-Token` header on ALL write requests (POST/PATCH/PUT/DELETE).
async fn security_middleware(
    State(h): State<DaemonHandle>,
    req: Request,
    next: Next,
) -> Response {
    if req.headers().contains_key(header::ORIGIN) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "origin header not allowed" })),
        )
            .into_response();
    }

    let expected_ip = format!("127.0.0.1:{}", h.port);
    let expected_lh = format!("localhost:{}", h.port);
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|host| {
            host.eq_ignore_ascii_case(&expected_ip) || host.eq_ignore_ascii_case(&expected_lh)
        })
        .unwrap_or(false);
    if !host_ok {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "error": "invalid host header" })),
        )
            .into_response();
    }

    let is_write = !matches!(*req.method(), Method::GET | Method::HEAD);
    if is_write {
        let supplied = req
            .headers()
            .get(TOKEN_HEADER_NAME)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if supplied != h.auth_token {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "ok": false, "error": "missing or invalid X-Island-Token" })),
            )
                .into_response();
        }
    }

    next.run(req).await
}

async fn show_instance_handler(State(h): State<DaemonHandle>) -> Json<Value> {
    let _ = h.show_tx.send(WindowAction::SecondInstance);
    Json(json!({ "ok": true }))
}

async fn window_handler(State(h): State<DaemonHandle>, AxumPath(action): AxumPath<String>) -> StatusCode {
    let request = match action.as_str() {
        "hide" => WindowAction::Hide,
        "show" => WindowAction::Show,
        _ => return StatusCode::BAD_REQUEST,
    };
    if h.show_tx.send(request).is_ok() {
        StatusCode::ACCEPTED
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

async fn health_handler(State(h): State<DaemonHandle>) -> Json<Value> {
    let uptime_ms = (Utc::now() - h.started_at).num_milliseconds().max(0);
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "port": h.port,
        "uptime_ms": uptime_ms
    }))
}

async fn state_handler(State(h): State<DaemonHandle>) -> Json<IslandSnapshot> {
    Json(h.snapshot())
}

async fn ingest_event_handler(
    State(h): State<DaemonHandle>,
    Json(ev): Json<AttentionEvent>,
) -> (StatusCode, Json<Value>) {
    // Real end-to-end doctor hook probe: validate attribution WITHOUT adding a phantom agent to UI!
    if ev.session_id == DOCTOR_PROBE_SESSION_ID {
        let matched = {
            let guard = h.store.lock().unwrap();
            ev.cwd
                .as_deref()
                .and_then(|c| guard.match_project_for_cwd(c))
                .map(|p| p.id.clone())
        };
        {
            let mut lp = h.last_probe.lock().unwrap();
            *lp = Some(DoctorProbeRecord {
                cwd: ev.cwd.clone(),
                matched_project_id: matched.clone(),
                received_at: Utc::now(),
            });
        }
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "probe": true,
                "accepted": matched.is_some(),
                "project_id": matched
            })),
        );
    }

    if ev.harness == "codex" && ev.source.as_deref() == Some("hook")
        && !ev.is_executor
        && !h.store.lock().unwrap().knows_codex(&ev.session_id)
    {
        if let Some(home) = h.user_home.clone() {
            let sid = ev.session_id.clone();
            if let Ok(Some(meta)) = tokio::task::spawn_blocking(move || {
                crate::adapters::codex::notify_meta(&home, &sid)
            }).await {
                let retracted = h.store.lock().unwrap().note_codex_meta(meta);
                if retracted { h.broadcast_now(); }
            }
        }
    }

    let pid_to_watch = if ev.remote_host.is_none() {
        ev.terminal.as_ref().and_then(|t| t.pid)
    } else {
        None
    };
    let urgent = ev.mode == AgentMode::Wait;
    let accepted = {
        let mut guard = h.store.lock().unwrap();
        guard.apply_event(ev)
    };
    if let Some(pid) = pid_to_watch {
        h.pid_watcher.watch_pid(pid);
    }
    if accepted {
        h.tx.changed(urgent);
    }
    (StatusCode::OK, Json(json!({ "ok": true, "accepted": accepted })))
}

async fn doctor_probe_status_handler(State(h): State<DaemonHandle>) -> Json<Value> {
    let guard = h.last_probe.lock().unwrap();
    match &*guard {
        Some(rec) => Json(json!({
            "ok": true,
            "received": true,
            "cwd": rec.cwd,
            "matched_project_id": rec.matched_project_id,
            "received_at": rec.received_at.to_rfc3339()
        })),
        None => Json(json!({ "ok": true, "received": false })),
    }
}

#[derive(Deserialize)]
struct DoctorProbeReq {
    cwd: String,
}

async fn doctor_probe_handler(
    State(h): State<DaemonHandle>,
    Json(req): Json<DoctorProbeReq>,
) -> Json<Value> {
    let matched = {
        let guard = h.store.lock().unwrap();
        guard.match_project_for_cwd(&req.cwd).map(|p| p.id.clone())
    };
    Json(json!({
        "ok": true,
        "accepted": matched.is_some(),
        "project_id": matched
    }))
}

async fn ingest_herdr_handler(
    State(h): State<DaemonHandle>,
    body: String,
) -> (StatusCode, Json<Value>) {
    let events = herdr_orca::parse_herdr_events(&body);
    if events.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "invalid herdr payload" })));
    }
    let urgent = events.iter().any(|ev| ev.mode == AgentMode::Wait);
    let accepted = {
        let mut guard = h.store.lock().unwrap();
        let mut any = false;
        for ev in events {
            any |= guard.apply_event(ev);
        }
        any
    };
    if accepted {
        h.tx.changed(urgent);
    }
    (StatusCode::OK, Json(json!({ "ok": true, "accepted": accepted })))
}

async fn ingest_orca_handler(
    State(h): State<DaemonHandle>,
    body: String,
) -> (StatusCode, Json<Value>) {
    let events = herdr_orca::parse_orca_events(&body);
    if events.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "ok": false, "error": "invalid orca payload" })));
    }
    let urgent = events.iter().any(|ev| ev.mode == AgentMode::Wait);
    let accepted = {
        let mut guard = h.store.lock().unwrap();
        let mut any = false;
        for ev in events {
            any |= guard.apply_event(ev);
        }
        any
    };
    if accepted {
        h.tx.changed(urgent);
    }
    (StatusCode::OK, Json(json!({ "ok": true, "accepted": accepted })))
}

async fn set_join_handler(
    State(h): State<DaemonHandle>,
    Json(banner): Json<Option<JoinBanner>>,
) -> Json<Value> {
    {
        let mut guard = h.store.lock().unwrap();
        guard.set_join_banner(banner);
    }
    h.broadcast_now();
    Json(json!({ "ok": true }))
}

async fn list_projects_handler(State(h): State<DaemonHandle>) -> Json<Vec<Project>> {
    let guard = h.store.lock().unwrap();
    Json(guard.projects().to_vec())
}

async fn list_sessions_handler(State(h): State<DaemonHandle>) -> Json<Vec<SessionSummary>> {
    let mut guard = h.store.lock().unwrap();
    Json(guard.list_sessions(Utc::now()))
}

async fn bind_session_handler(
    State(h): State<DaemonHandle>,
    Json(req): Json<BindSessionRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mut res = {
        let mut guard = h.store.lock().unwrap();
        guard
            .bind_session(req)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    };
    let target_key = format!("{}:{}", res.project.id, res.binding.session_id);
    let needs_hydration = !res.promoted && {
        let guard = h.store.lock().unwrap();
        !guard.has_session_key(&target_key)
    };
    if needs_hydration {
        if let Some(uh) = h.user_home.clone() {
            let harness = res.binding.harness.clone();
            let sid = res.binding.session_id.clone();
            let events = tokio::task::spawn_blocking(move || {
                crate::store::hydrate_session_from_native_files(&uh, &harness, &sid)
            })
            .await
            .unwrap_or_default();
            if !events.is_empty() {
                let mut guard = h.store.lock().unwrap();
                if guard.apply_hydrated_bound_events(&target_key, events) {
                    res.promoted = true;
                }
            }
        }
    }
    let snap = h.tx.publish();
    let visible = snap.projects.iter().flat_map(|p| &p.agents).any(|a| a.key == target_key);
    Ok(Json(json!({
        "ok": true,
        "visible": visible,
        "offline": false,
        "binding": res.binding,
        "project": res.project,
        "project_created": res.project_created,
        "promoted": res.promoted
    })))
}

async fn unbind_session_handler(
    State(h): State<DaemonHandle>,
    Json(req): Json<UnbindSessionRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let removed = {
        let mut guard = h.store.lock().unwrap();
        guard
            .unbind_session(&req.session_id, req.harness.as_deref())
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    h.broadcast_now();
    Ok(Json(json!({ "ok": true, "removed": removed })))
}

async fn update_session_title_handler(
    State(h): State<DaemonHandle>,
    Json(req): Json<UpdateSessionTitleRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let updated = {
        let mut guard = h.store.lock().unwrap();
        guard
            .update_session_title(&req.session_id, req.harness.as_deref(), &req.title)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if updated {
        h.broadcast_now();
    }
    Ok(Json(json!({ "ok": true, "updated": updated })))
}

async fn register_project_handler(
    State(h): State<DaemonHandle>,
    Json(req): Json<RegisterProjectRequest>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let harness_color = known_harness_color(req.harness.as_deref().unwrap_or("claude"))
        .unwrap_or("#E8906B")
        .to_string();
    let (project, created) = {
        let mut guard = h.store.lock().unwrap();
        guard
            .register_project(req)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    };

    if created {
        let banner_ts = Utc::now();
        let banner = JoinBanner {
            project_id: project.id.clone(),
            name: project.name.clone(),
            desc: project.desc.clone(),
            color: project.color.clone(),
            creature: harness_color,
            phase: JoinPhase::Joined,
            reason: None,
            project_path: Some(project.path.clone()),
            config_path: None,
            doctor_step: None,
            updated_at: banner_ts,
        };
        {
            let mut guard = h.store.lock().unwrap();
            guard.set_join_banner(Some(banner));
        }
        h.broadcast_now();

        let h_clear = h.clone();
        let pid = project.id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
            {
                let mut guard = h_clear.store.lock().unwrap();
                // Only clear if the current join banner is still THIS Joined banner (never wipe a Failed doctor card!)
                let same = guard
                    .join_banner()
                    .map(|b| {
                        b.phase == JoinPhase::Joined
                            && b.project_id == pid
                            && b.updated_at == banner_ts
                    })
                    .unwrap_or(false);
                if same {
                    guard.set_join_banner(None);
                }
            }
            h_clear.broadcast_now();
            tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
            {
                let mut guard = h_clear.store.lock().unwrap();
                let snap = guard.snapshot(Utc::now(), true);
                if snap.fresh_project_id.as_deref() == Some(pid.as_str()) {
                    guard.clear_fresh();
                }
            }
            h_clear.broadcast_now();
        });
    } else {
        // Re-registering an existing project: clear any transient Joining spinner immediately
        {
            let mut guard = h.store.lock().unwrap();
            if guard
                .join_banner()
                .map(|b| b.phase == JoinPhase::Joining)
                .unwrap_or(false)
            {
                guard.set_join_banner(None);
            }
        }
        h.broadcast_now();
    }

    Ok(Json(json!({ "ok": true, "created": created, "project": project })))
}

#[derive(Deserialize)]
struct PatchProjectReq {
    name: Option<String>,
    color: Option<String>,
}

async fn patch_project_handler(
    State(h): State<DaemonHandle>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PatchProjectReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mut changed = false;
    {
        let mut guard = h.store.lock().unwrap();
        if let Some(name) = req.name {
            changed |= guard
                .rename_project(&id, &name)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        if let Some(color) = req.color {
            changed |= guard
                .recolor_project(&id, &color)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
    }
    if changed {
        h.broadcast_now();
    }
    Ok(Json(json!({ "ok": true, "changed": changed })))
}

async fn delete_project_handler(
    State(h): State<DaemonHandle>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let removed = {
        let mut guard = h.store.lock().unwrap();
        guard
            .remove_project(&id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if removed {
        h.broadcast_now();
    }
    Ok(Json(json!({ "ok": true, "removed": removed })))
}

async fn list_todos_handler(State(h): State<DaemonHandle>) -> Json<Vec<TodoItem>> {
    let guard = h.store.lock().unwrap();
    Json(guard.todos().to_vec())
}

#[derive(Deserialize)]
struct AddTodoReq {
    text: String,
    project_id: Option<String>,
}

async fn add_todo_handler(
    State(h): State<DaemonHandle>,
    Json(req): Json<AddTodoReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let item = {
        let mut guard = h.store.lock().unwrap();
        guard
            .add_todo(&req.text, req.project_id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    h.broadcast_now();
    Ok(Json(json!({ "ok": true, "todo": item })))
}

#[derive(Deserialize)]
struct PatchTodoReq {
    toggle: Option<bool>,
    project_id: Option<Option<String>>,
}

async fn patch_todo_handler(
    State(h): State<DaemonHandle>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<PatchTodoReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let mut changed = false;
    {
        let mut guard = h.store.lock().unwrap();
        if req.toggle == Some(true) {
            changed |= guard
                .toggle_todo(&id)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        if let Some(pid) = req.project_id {
            changed |= guard
                .move_todo(&id, pid)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
    }
    if changed {
        h.broadcast_now();
    }
    Ok(Json(json!({ "ok": true, "changed": changed })))
}

async fn delete_todo_handler(
    State(h): State<DaemonHandle>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let deleted = {
        let mut guard = h.store.lock().unwrap();
        guard
            .delete_todo(&id)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    };
    if deleted {
        h.broadcast_now();
    }
    Ok(Json(json!({ "ok": true, "deleted": deleted })))
}

async fn jump_project_handler(
    State(h): State<DaemonHandle>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<JumpResult>, (StatusCode, String)> {
    let (proj, session) = {
        let guard = h.store.lock().unwrap();
        let proj = guard
            .projects()
            .iter()
            .find(|p| p.id == id)
            .cloned()
            .ok_or((StatusCode::NOT_FOUND, "project not found".to_string()))?;
        let session = guard.best_session_for_project(&id).cloned();
        (proj, session)
    };
    let result = jump_to_session(session.as_ref(), &proj.name, &proj.path);
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_client::get_json_fast;
    use tempfile::tempdir;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_end_to_end_register_event_and_snapshot() {
        use crate::http_client::post_json_fast_with_home;
        let dir = tempdir().unwrap();
        let proj_dir = dir.path().join("myrepo");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(proj_dir.join("README.md"), "# 收费后台\n").unwrap();

        let daemon = start_daemon(dir.path().to_path_buf(), 0, None).await.unwrap();
        let port = daemon.handle.port;

        let health: Value = get_json_fast(port, "/health", 500).unwrap();
        assert_eq!(health["ok"], true);

        let reg = RegisterProjectRequest {
            path: proj_dir.to_string_lossy().to_string(),
            name: None,
            desc: None,
            color: None,
            harness: Some("claude".into()),
        };
        post_json_fast_with_home(dir.path(), port, "/v1/projects/register", &reg, 500).unwrap();

        let ev = AttentionEvent {
            session_id: "sess-1".into(),
            project_id: None,
            cwd: Some(proj_dir.to_string_lossy().to_string()),
            harness: "claude".into(),
            mode: AgentMode::Wait,
            short: Some("想删迁移目录".into()),
            label: Some("想删除 migrations 目录".into()),
            traj_text: Some("停下来等你确认：删除 migrations 目录".into()),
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
        };
        post_json_fast_with_home(dir.path(), port, "/v1/event", &ev, 500).unwrap();

        let snap: IslandSnapshot = get_json_fast(port, "/state", 500).unwrap();
        assert_eq!(snap.projects.len(), 1);
        assert_eq!(snap.projects[0].name, "myrepo");
        assert_eq!(snap.projects[0].desc, "收费后台");
        assert_eq!(snap.projects[0].score, 0);
        assert_eq!(snap.projects[0].note, "等你");
        assert!(snap.alert.is_some());
    }
}
