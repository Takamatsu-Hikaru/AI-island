use chrono::Utc;
use island_core::doctor::run_doctor;
use island_core::http_client::{
    post_json_fast_with_home, read_daemon_port, DEFAULT_DAEMON_PORT,
};
use island_core::model::{IslandSnapshot, JoinBanner, JoinPhase, JumpResult};
use island_core::paths::island_home;
use island_core::server::{start_daemon, DaemonHandle, RunningDaemon, WindowAction};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast::error::RecvError;
use island_core::single_instance::{SingleInstanceGuard, DEFAULT_MUTEX_NAME};
use island_core::win_jump::jump_to_session;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
#[cfg(not(windows))]
use tauri::{LogicalPosition, LogicalSize};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

struct AppState {
    daemon: DaemonHandle,
    _running: Mutex<Option<RunningDaemon>>,
}

// The first compact layout can be reported before the WebView is listening.
// Check only once, and stop as soon as a populated view has been observed.
#[derive(Default)]
struct StartupView {
    checked: AtomicBool,
    populated: AtomicBool,
}

impl StartupView {
    fn observe(&self, count: usize) -> bool {
        if count > 0 {
            self.populated.store(true, Ordering::Release);
        }
        !self.checked.swap(true, Ordering::AcqRel) && count == 0
    }

    fn needs_refresh(&self) -> bool {
        !self.populated.load(Ordering::Acquire)
    }
}

struct Visibility {
    hidden: AtomicBool,
    item: MenuItem<tauri::Wry>,
}

fn hidden(app: &AppHandle) -> bool {
    app.try_state::<Visibility>().is_some_and(|v| v.hidden.load(Ordering::Acquire))
}

// All transitions run on the Tauri event loop. Only an explicit user action
// restores a hidden island. No control of the system cursor is involved.
fn set_hidden(app: &AppHandle, hide: bool) {
    let Some(win) = app.get_webview_window("main") else { return };
    let vis = app.state::<Visibility>();
    if vis.hidden.load(Ordering::Acquire) == hide { return; }
    if hide {
        if win.hide().is_err() { return; }
        vis.hidden.store(true, Ordering::Release);
        if let Some(overlay) = app.get_webview_window("overlay") {
            let _ = overlay.hide();
        }
        let _ = win.set_focusable(false);
        let _ = app.emit("island:blur", ());
        let _ = vis.item.set_text("显示灵动岛");
    } else {
        let daemon = &app.state::<AppState>().daemon;
        let current = {
            let mut store = daemon.store.lock().unwrap();
            // Restore outstanding waits, never replay their temporary pop-up.
            store.clear_alert();
            store.snapshot(Utc::now(), true)
        };
        let _ = app.emit("island:snapshot", current);
        if win.show().is_err() { return; }
        vis.hidden.store(false, Ordering::Release);
        let _ = vis.item.set_text("隐藏灵动岛");
    }
}

fn toggle_expand(app: &AppHandle) {
    if hidden(app) {
        set_hidden(app, false);
    } else {
        let _ = app.emit("island:toggle-expand", ());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrontendDiag {
    view: String,
    shell_width: i32,
    shell_height: i32,
    shell_left: i32,
    shell_top: i32,
    border_radius: String,
    background: String,
    text: String,
    project_count: usize,
}

#[cfg(windows)]
fn apply_windows_dwm_attributes(win: &tauri::WebviewWindow) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_DONOTROUND,
    };

    let Ok(raw) = win.hwnd() else {
        return;
    };
    let hwnd = raw.0 as HWND;
    unsafe {
        // Disable Windows 11 OS corner override & 1px rectangular DWM border without mutating tao's GWL_STYLE or alpha surface
        let corner: u32 = DWMWCP_DONOTROUND as u32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let no_border: u32 = 0xFFFFFFFE; // DWMWA_COLOR_NONE
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &no_border as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(not(windows))]
fn apply_windows_dwm_attributes(_win: &tauri::WebviewWindow) {}

#[cfg(windows)]
fn write_window_diag(win: &tauri::WebviewWindow, tag: &str, frontend: Option<&FrontendDiag>) {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetClassNameW, GetClientRect, GetWindowLongW, GetWindowRect, IsIconic,
        IsWindowVisible, GWL_EXSTYLE, GWL_STYLE,
    };

    let Ok(raw) = win.hwnd() else {
        return;
    };
    let hwnd = raw.0 as HWND;

    unsafe extern "system" fn enum_child_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let vec = &mut *(lparam as *mut Vec<serde_json::Value>);
        let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        GetWindowRect(child, &mut wr);
        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(child, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        let cls = String::from_utf16_lossy(&cls_buf[..cls_len.max(0) as usize]);
        vec.push(serde_json::json!({
            "hwnd": format!("0x{:X}", child as usize),
            "class": cls,
            "visible": IsWindowVisible(child) != 0,
            "rect": [wr.left, wr.top, wr.right, wr.bottom],
            "size": [wr.right - wr.left, wr.bottom - wr.top],
        }));
        1
    }

    let (is_visible, is_iconic, cloaked, wr, cr, ext, style, ex_style, children) = unsafe {
        let mut wr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut cr = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut ext = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut cloaked: u32 = 0;
        GetWindowRect(hwnd, &mut wr);
        GetClientRect(hwnd, &mut cr);
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            &mut ext as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let mut children: Vec<serde_json::Value> = Vec::new();
        EnumChildWindows(hwnd, Some(enum_child_cb), &mut children as *mut _ as LPARAM);
        (
            IsWindowVisible(hwnd) != 0,
            IsIconic(hwnd) != 0,
            cloaked,
            wr,
            cr,
            ext,
            style,
            ex_style,
            children,
        )
    };

    let monitor = win.primary_monitor().ok().flatten().map(|m| {
        serde_json::json!({
            "size": [m.size().width, m.size().height],
            "position": [m.position().x, m.position().y],
            "scale_factor": m.scale_factor(),
        })
    });

    let payload = serde_json::json!({
        "timestamp": Utc::now().to_rfc3339(),
        "tag": tag,
        "pid": std::process::id(),
        "hwnd": format!("0x{:X}", hwnd as usize),
        "is_visible": is_visible,
        "is_iconic": is_iconic,
        "cloaked": cloaked,
        "window_rect": [wr.left, wr.top, wr.right, wr.bottom],
        "window_size": [wr.right - wr.left, wr.bottom - wr.top],
        "client_size": [cr.right - cr.left, cr.bottom - cr.top],
        "extended_frame_bounds": [ext.left, ext.top, ext.right, ext.bottom],
        "style": format!("0x{:08X}", style),
        "ex_style": format!("0x{:08X}", ex_style),
        "monitor": monitor,
        "child_windows": children,
        "frontend": frontend,
    });

    let diag_path = island_home().join("window-diag.json");
    if let Ok(text) = serde_json::to_string_pretty(&payload) {
        let _ = std::fs::write(diag_path, text);
    }
}

#[cfg(not(windows))]
fn write_window_diag(_win: &tauri::WebviewWindow, _tag: &str, _frontend: Option<&FrontendDiag>) {}

/// Compute physical pixel `(x, y, width, height)` for top-center placement on a monitor.
fn compute_top_center_phys(
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    scale: f64,
    logical_w: f64,
    logical_h: f64,
) -> (i32, i32, i32, i32) {
    let scale = scale.max(0.5);
    let phys_w = (logical_w * scale).round().max(1.0) as i32;
    let phys_h = (logical_h * scale).round().max(1.0) as i32;
    let phys_x = mon_x + (((mon_w as i32) - phys_w) / 2).max(0);
    let phys_y = mon_y;
    (phys_x, phys_y, phys_w, phys_h)
}

#[cfg(windows)]
fn position_top_center(win: &tauri::WebviewWindow, width: f64, height: f64) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE,
    };

    if let (Ok(raw), Ok(Some(monitor))) = (win.hwnd(), win.primary_monitor()) {
        let (x, y, w, h) = compute_top_center_phys(
            monitor.position().x,
            monitor.position().y,
            monitor.size().width,
            monitor.scale_factor(),
            width,
            height,
        );
        let hwnd = raw.0 as HWND;
        // Single atomic SetWindowPos in physical pixels eliminates the 1-frame horizontal jump
        // caused by separate set_size + set_position calls.
        unsafe {
            SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
        }
        return;
    }
    let _ = win.set_always_on_top(true);
}

#[cfg(not(windows))]
fn position_top_center(win: &tauri::WebviewWindow, width: f64, height: f64) {
    let _ = win.set_size(LogicalSize::new(width, height));
    if let Ok(Some(monitor)) = win.primary_monitor() {
        let scale = monitor.scale_factor();
        let screen_w = monitor.size().width as f64 / scale;
        let origin_x = monitor.position().x as f64 / scale;
        let origin_y = monitor.position().y as f64 / scale;
        let x = origin_x + ((screen_w - width) / 2.0).max(0.0);
        let _ = win.set_position(LogicalPosition::new(x, origin_y));
    }
    let _ = win.set_always_on_top(true);
}

#[tauri::command]
fn get_snapshot(state: State<'_, AppState>) -> IslandSnapshot {
    state.daemon.snapshot()
}

#[tauri::command]
fn set_window_bounds(app: AppHandle, width: f64, height: f64, focusable: bool, focus: bool) {
    if let Some(win) = app.get_webview_window("main") {
        position_top_center(&win, width, height);
        let focusable = focusable && !hidden(&app);
        let _ = win.set_focusable(focusable);
        if focusable && focus {
            let _ = win.set_focus();
        }
    }
}

#[tauri::command]
fn report_frontend_diag(app: AppHandle, diag: FrontendDiag) {
    if let Some(win) = app.get_webview_window("main") {
        write_window_diag(&win, "frontend", Some(&diag));
    }
    if app.state::<StartupView>().observe(diag.project_count) {
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
            if hidden(&app) || !app.state::<StartupView>().needs_refresh() {
                return;
            }
            if let Some(state) = app.try_state::<AppState>() {
                if !state.daemon.store.lock().unwrap().projects().is_empty() {
                    tracing::info!("Refreshing empty initial view from populated registry");
                    state.daemon.broadcast_now();
                }
            }
        });
    }
}

#[tauri::command]
fn mark_project_seen(state: State<'_, AppState>, project_id: String) {
    let retiring = {
        let mut guard = state.daemon.store.lock().unwrap();
        guard.mark_project_seen(&project_id)
    };
    if retiring.is_empty() {
        return;
    }
    state.daemon.broadcast_now();

    let handle = state.daemon.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        {
            let mut guard = handle.store.lock().unwrap();
            guard.finish_leaving(&retiring);
        }
        handle.broadcast_now();
    });
}

#[tauri::command]
fn clear_alert(state: State<'_, AppState>) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        guard.clear_alert();
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn dismiss_join(state: State<'_, AppState>) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        guard.set_join_banner(None);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn retry_doctor(state: State<'_, AppState>, project_path: Option<String>) {
    let config_root = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let home = island_home();
    let proj = project_path.as_ref().map(PathBuf::from);
    let report = run_doctor(&config_root, &home, proj.as_deref());
    {
        let mut guard = state.daemon.store.lock().unwrap();
        if report.ok {
            guard.set_join_banner(None);
        } else {
            // Explicitly update the failed card with the latest step, reason, config_path, and timestamp!
            let prev = guard.join_banner().cloned();
            let name = prev
                .as_ref()
                .map(|b| b.name.clone())
                .or_else(|| {
                    proj.as_ref()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().to_string())
                })
                .unwrap_or_else(|| "project".to_string());
            let creature = prev
                .as_ref()
                .map(|b| b.creature.clone())
                .unwrap_or_else(|| "#E8906B".to_string());
            let desc = prev.as_ref().map(|b| b.desc.clone()).unwrap_or_default();
            let project_id = prev
                .as_ref()
                .map(|b| b.project_id.clone())
                .unwrap_or_else(|| name.to_ascii_lowercase());
            guard.set_join_banner(Some(JoinBanner {
                project_id,
                name,
                desc,
                color: "#FFB340".to_string(),
                creature,
                phase: JoinPhase::Failed,
                reason: report.failed_reason.clone(),
                project_path: project_path.or_else(|| prev.and_then(|b| b.project_path)),
                config_path: report.failed_config_path.clone(),
                doctor_step: report.failed_step,
                updated_at: Utc::now(),
            }));
        }
    }
    state.daemon.broadcast_now();
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct JumpFxPayload {
    color: String,
    start_x: f64,
    start_y: f64,
    target_rect: [f64; 4],
    viewport_width: f64,
    viewport_height: f64,
}

#[cfg(windows)]
fn configure_click_through_overlay(win: &tauri::WebviewWindow) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    };

    apply_windows_dwm_attributes(win);
    let _ = win.set_ignore_cursor_events(true);
    let _ = win.set_focusable(false);
    let _ = win.set_always_on_top(true);
    let _ = win.set_skip_taskbar(true);

    if let Ok(raw) = win.hwnd() {
        let hwnd = raw.0 as HWND;
        unsafe {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let next = ex | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
            SetWindowLongW(hwnd, GWL_EXSTYLE, next as i32);
        }
    }
}

#[cfg(not(windows))]
fn configure_click_through_overlay(win: &tauri::WebviewWindow) {
    let _ = win.set_ignore_cursor_events(true);
    let _ = win.set_focusable(false);
}

#[cfg(windows)]
fn show_overlay_window_noactivate(
    win: &tauri::WebviewWindow,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    };

    if let Ok(raw) = win.hwnd() {
        let hwnd = raw.0 as HWND;
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

#[cfg(not(windows))]
fn show_overlay_window_noactivate(
    win: &tauri::WebviewWindow,
    _x: i32,
    _y: i32,
    _w: i32,
    _h: i32,
) {
    let _ = win.show();
}

fn trigger_jump_overlay(app: &AppHandle, color: &str, target_rect_phys: [i32; 4]) {
    if hidden(app) { return; }
    let Some(overlay) = app.get_webview_window("overlay") else {
        return;
    };
    let Ok(Some(monitor)) = overlay.primary_monitor() else {
        return;
    };
    let scale = monitor.scale_factor().max(0.5);
    let mon_x = monitor.position().x;
    let mon_y = monitor.position().y;
    let mon_w = monitor.size().width as i32;
    let mon_h = monitor.size().height as i32;

    configure_click_through_overlay(&overlay);
    show_overlay_window_noactivate(&overlay, mon_x, mon_y, mon_w, mon_h);

    let vw = mon_w as f64 / scale;
    let vh = mon_h as f64 / scale;
    let l = (target_rect_phys[0] - mon_x) as f64 / scale;
    let t = (target_rect_phys[1] - mon_y) as f64 / scale;
    let r = (target_rect_phys[2] - mon_x) as f64 / scale;
    let b = (target_rect_phys[3] - mon_y) as f64 / scale;

    let payload = JumpFxPayload {
        color: color.to_string(),
        start_x: vw / 2.0,
        start_y: 18.0,
        target_rect: [l, t, r, b],
        viewport_width: vw,
        viewport_height: vh,
    };
    let _ = app.emit_to("overlay", "island:jump-fx", payload);

    let app_hide = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1080)).await;
        if let Some(ov) = app_hide.get_webview_window("overlay") {
            let _ = ov.hide();
        }
    });
}

#[tauri::command]
fn jump_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
    session_id: Option<String>,
) -> JumpResult {
    let (proj, session) = {
        let guard = state.daemon.store.lock().unwrap();
        let Some(p) = guard.projects().iter().find(|p| p.id == project_id).cloned() else {
            return JumpResult {
                ok: false,
                used_fallback: false,
                target_label: project_id,
                message: "项目不存在".to_string(),
                target_rect: None,
            };
        };
        let session = guard
            .find_session_for_project(&project_id, session_id.as_deref())
            .cloned();
        (p, session)
    };
    let res = jump_to_session(session.as_ref(), &proj.name, &proj.path);
    if res.ok {
        if let Some(rect) = res.target_rect {
            trigger_jump_overlay(&app, &proj.color, rect);
        }
    }
    res
}

#[tauri::command]
fn add_todo(state: State<'_, AppState>, text: String, project_id: Option<String>) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.add_todo(&text, project_id);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn toggle_todo(state: State<'_, AppState>, id: String) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.toggle_todo(&id);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn move_todo(state: State<'_, AppState>, id: String, project_id: Option<String>) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.move_todo(&id, project_id);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn delete_todo(state: State<'_, AppState>, id: String) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.delete_todo(&id);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn rename_project(state: State<'_, AppState>, project_id: String, name: String) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.rename_project(&project_id, &name);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn recolor_project(state: State<'_, AppState>, project_id: String, color: String) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.recolor_project(&project_id, &color);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn remove_project(state: State<'_, AppState>, project_id: String) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.remove_project(&project_id);
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn toggle_theme(state: State<'_, AppState>) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.toggle_theme();
    }
    state.daemon.broadcast_now();
}

#[tauri::command]
fn toggle_egg(state: State<'_, AppState>) {
    {
        let mut guard = state.daemon.store.lock().unwrap();
        let _ = guard.toggle_egg();
    }
    state.daemon.broadcast_now();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt::init();

    // Enforce single desktop instance via named Windows mutex (`Local\AgentIsland`).
    // If another instance is already running, notify it to reveal itself and exit cleanly.
    let _single_instance_guard = if std::env::var("AGENT_ISLAND_SKIP_MUTEX").ok().as_deref() == Some("1") {
        None
    } else {
        match SingleInstanceGuard::try_acquire(DEFAULT_MUTEX_NAME) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                let home = island_home();
                let port = read_daemon_port(&home);
                let _ = post_json_fast_with_home(&home, port, "/v1/show", &serde_json::json!({}), 400);
                return;
            }
            Err(_) => None,
        }
    };

    tauri::Builder::default()
        .manage(StartupView::default())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        let handle = app.clone();
                        let _ = app.run_on_main_thread(move || toggle_expand(&handle));
                    }
                })
                .build(),
        )
        .on_window_event(|window, event| {
            if let WindowEvent::Focused(false) = event {
                let _ = window.emit("island:blur", ());
            }
        })
        .setup(|app| {
            let home = island_home();
            let user_home = dirs::home_dir();
            let port = std::env::var("AGENT_ISLAND_PORT")
                .ok()
                .and_then(|s| s.trim().parse::<u16>().ok())
                .filter(|&p| p > 0)
                .unwrap_or(DEFAULT_DAEMON_PORT);
            let running = tauri::async_runtime::block_on(start_daemon(
                home,
                port,
                user_home,
            ))?;
            let daemon = running.handle.clone();

            // Only the main WebView consumes state. A hidden window refreshes
            // directly from the store on restore. Skip stale frames on overload.
            let mut rx = daemon.tx.subscribe();
            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let snap = match rx.recv().await {
                        Ok(snapshot) => snapshot,
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    };
                    if !hidden(&app_handle) {
                        let _ = app_handle.emit_to("main", "island:snapshot", snap.as_ref());
                    }
                }
            });

            let mut show_rx = daemon.show_tx.subscribe();
            let show_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    let action = match show_rx.recv().await {
                        Ok(action) => action,
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    };
                    let handle = show_app.clone();
                    let _ = show_app.run_on_main_thread(move || match action {
                        WindowAction::SecondInstance if !hidden(&handle) => toggle_expand(&handle),
                        WindowAction::SecondInstance => (),
                        WindowAction::Hide => set_hidden(&handle, true),
                        WindowAction::Show => set_hidden(&handle, false),
                    });
                }
            });

            app.manage(AppState {
                daemon: daemon.clone(),
                _running: Mutex::new(Some(running)),
            });

            // Position frameless capsule top-center on primary monitor (non-focusable, pure alpha transparency)
            if let Some(win) = app.get_webview_window("main") {
                apply_windows_dwm_attributes(&win);
                position_top_center(&win, 370.0, 34.0);
                let _ = win.set_always_on_top(true);
                let _ = win.set_skip_taskbar(true);
                let _ = win.set_focusable(false);
                let _ = win.show();
                write_window_diag(&win, "setup", None);
            }
            if let Some(ov) = app.get_webview_window("overlay") {
                configure_click_through_overlay(&ov);
                let _ = ov.hide();
            }

            // Register global shortcut: Ctrl+Alt+Space (Windows-safe default per DESIGN.md)
            let shortcut = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::Space);
            let _ = app.global_shortcut().register(shortcut);

            // System tray menu
            let toggle_item = MenuItem::with_id(app, "toggle", "展开 / 收起 (Ctrl+Alt+Space)", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 Agent 灵动岛", true, None::<&str>)?;
            let visibility = MenuItem::with_id(app, "visibility", "隐藏灵动岛", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&toggle_item, &visibility, &quit_item])?;
            app.manage(Visibility { hidden: AtomicBool::new(false), item: visibility });

            let mut tray_builder = TrayIconBuilder::new()
                .menu(&menu)
                .tooltip("Agent 灵动岛")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "toggle" => toggle_expand(app),
                    "visibility" => set_hidden(app, !hidden(app)),
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                });
            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            let _ = tray_builder.build(app)?;

            // Emit initial snapshot
            let init_snap = {
                let mut guard = daemon.store.lock().unwrap();
                guard.snapshot(Utc::now(), true)
            };
            let _ = app.emit("island:snapshot", init_snap);

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            set_window_bounds,
            report_frontend_diag,
            mark_project_seen,
            clear_alert,
            dismiss_join,
            retry_doctor,
            jump_project,
            add_todo,
            toggle_todo,
            move_todo,
            delete_todo,
            rename_project,
            recolor_project,
            remove_project,
            toggle_theme,
            toggle_egg
        ])
        .run(tauri::generate_context!())
        .expect("error while running Agent Island desktop app");
}

#[cfg(test)]
mod tests {
    use super::compute_top_center_phys;

    #[test]
    fn computes_top_center_physical_pixels_at_various_dpi_scales() {
        // 1920x1080 @ 100% DPI: compact 370x34 -> x = (1920-370)/2 = 775
        assert_eq!(
            compute_top_center_phys(0, 0, 1920, 1.0, 370.0, 34.0),
            (775, 0, 370, 34)
        );
        // 2560x1440 @ 125% DPI: expanded 600x400 -> phys 750x500 -> x = (2560-750)/2 = 905
        assert_eq!(
            compute_top_center_phys(0, 0, 2560, 1.25, 600.0, 400.0),
            (905, 0, 750, 500)
        );
        // Secondary/offset monitor origin (1920, 100) @ 150% DPI: 400x78 -> phys 600x117
        assert_eq!(
            compute_top_center_phys(1920, 100, 3840, 1.5, 400.0, 78.0),
            (1920 + (3840 - 600) / 2, 100, 600, 117)
        );
    }
}

#[cfg(test)]
mod startup_tests {
    use super::StartupView;

    #[test]
    fn first_empty_view_requests_one_check_and_real_data_cancels_it() {
        let view = StartupView::default();
        assert!(view.observe(0));
        assert!(!view.observe(0));
        assert!(view.needs_refresh());
        assert!(!view.observe(1));
        assert!(!view.needs_refresh());
        assert!(!view.observe(0));
        assert!(!view.needs_refresh());

        let ready = StartupView::default();
        assert!(!ready.observe(1));
        assert!(!ready.observe(0));
        assert!(!ready.needs_refresh());
    }
}
