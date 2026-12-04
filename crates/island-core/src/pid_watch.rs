use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Event-driven OS process exit monitor.
/// On Windows, uses `RegisterWaitForSingleObject` with `WT_EXECUTEONLYONCE` on each agent PID's
/// `SYNCHRONIZE` handle — zero polling, instant wakeup when the process exits.
pub struct ProcessExitWatcher {
    tx: mpsc::UnboundedSender<u32>,
    #[cfg(windows)]
    watched: Arc<Mutex<HashMap<u32, WatchedHandle>>>,
    #[cfg(not(windows))]
    watched: Arc<Mutex<HashMap<u32, ()>>>,
}

#[cfg(windows)]
struct WatchedHandle {
    proc_handle: windows_sys::Win32::Foundation::HANDLE,
    wait_handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for WatchedHandle {}
#[cfg(windows)]
unsafe impl Sync for WatchedHandle {}

#[cfg(windows)]
struct WaitContext {
    pid: u32,
    tx: mpsc::UnboundedSender<u32>,
    watched: Arc<Mutex<HashMap<u32, WatchedHandle>>>,
}

impl ProcessExitWatcher {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<u32>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                watched: Arc::new(Mutex::new(HashMap::new())),
            },
            rx,
        )
    }

    /// Begin watching `pid` for exit. Idempotent per PID.
    /// If the process has already exited (or cannot be opened because it does not exist),
    /// notifies the channel immediately so dead PIDs never linger.
    #[cfg(windows)]
    pub fn watch_pid(&self, pid: u32) {
        use std::ffi::c_void;
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, RegisterWaitForSingleObject, INFINITE,
            PROCESS_QUERY_LIMITED_INFORMATION, WT_EXECUTEONLYONCE,
        };
        const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;

        if pid == 0 || pid == std::process::id() {
            return;
        }
        {
            let guard = self.watched.lock().unwrap();
            if guard.contains_key(&pid) {
                return;
            }
        }

        const STILL_ACTIVE: u32 = 259;

        unsafe {
            let proc_handle =
                OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                // Process already exited (or inaccessible; verify via is_pid_alive)
                if !crate::win_jump::is_pid_alive(pid) {
                    let _ = self.tx.send(pid);
                }
                return;
            }

            // Double-check if already terminated before registering wait
            let mut exit_code: u32 = 0;
            if GetExitCodeProcess(proc_handle, &mut exit_code) != 0 && exit_code != STILL_ACTIVE {
                CloseHandle(proc_handle);
                let _ = self.tx.send(pid);
                return;
            }

            let ctx = Box::new(WaitContext {
                pid,
                tx: self.tx.clone(),
                watched: Arc::clone(&self.watched),
            });
            let ctx_ptr = Box::into_raw(ctx) as *mut c_void;

            let mut wait_handle: HANDLE = std::ptr::null_mut();
            let ok = RegisterWaitForSingleObject(
                &mut wait_handle,
                proc_handle,
                Some(wait_callback),
                ctx_ptr,
                INFINITE,
                WT_EXECUTEONLYONCE,
            );
            if ok == 0 {
                // Registration failed: reclaim Box & close handle
                let _ = Box::from_raw(ctx_ptr as *mut WaitContext);
                CloseHandle(proc_handle);
                return;
            }

            let mut guard = self.watched.lock().unwrap();
            guard.insert(
                pid,
                WatchedHandle {
                    proc_handle,
                    wait_handle,
                },
            );
        }
    }

    #[cfg(not(windows))]
    pub fn watch_pid(&self, pid: u32) {
        let mut guard = self.watched.lock().unwrap();
        guard.insert(pid, ());
    }
}

#[cfg(windows)]
unsafe extern "system" fn wait_callback(
    ctx_ptr: *mut std::ffi::c_void,
    _timer_or_wait_fired: u8,
) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::UnregisterWaitEx;

    let ctx = Box::from_raw(ctx_ptr as *mut WaitContext);
    let _ = ctx.tx.send(ctx.pid);

    let removed = {
        let mut guard = ctx.watched.lock().unwrap();
        guard.remove(&ctx.pid)
    };
    if let Some(wh) = removed {
        // Pass NULL completion event inside callback (non-blocking unregister per Win32 docs)
        let _ = UnregisterWaitEx(wh.wait_handle, std::ptr::null_mut());
        CloseHandle(wh.proc_handle);
    }
}

#[cfg(windows)]
impl Drop for ProcessExitWatcher {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Threading::UnregisterWaitEx;

        let entries: Vec<WatchedHandle> = {
            let mut guard = self.watched.lock().unwrap();
            guard.drain().map(|(_, v)| v).collect()
        };
        for wh in entries {
            unsafe {
                let _ = UnregisterWaitEx(wh.wait_handle, INVALID_HANDLE_VALUE);
                CloseHandle(wh.proc_handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_wait_fires_immediately_when_child_process_exits() {
        let (watcher, mut rx) = ProcessExitWatcher::new();
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 1 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let pid = child.id();
        watcher.watch_pid(pid);

        let notified = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for OS process exit notification");
        let _ = child.wait();
        assert_eq!(notified, Some(pid));
    }
}
