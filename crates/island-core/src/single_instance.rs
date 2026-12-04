/// Cross-process single-instance lock using a Windows named mutex (`Local\AgentIsland`).
/// Dropping the guard closes the mutex handle so subsequent instances can acquire it.
pub struct SingleInstanceGuard {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for SingleInstanceGuard {}
#[cfg(windows)]
unsafe impl Sync for SingleInstanceGuard {}

pub const DEFAULT_MUTEX_NAME: &str = r"Local\AgentIsland";

impl SingleInstanceGuard {
    /// Attempt to acquire a named mutex.
    /// Returns `Ok(Some(guard))` if this process is the sole owner,
    /// `Ok(None)` if another live instance already owns the mutex,
    /// or `Err` on unexpected OS error.
    #[cfg(windows)]
    pub fn try_acquire(name: &str) -> std::io::Result<Option<Self>> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let wide: Vec<u16> = OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return Ok(None);
            }
            Ok(Some(Self { handle }))
        }
    }

    #[cfg(not(windows))]
    pub fn try_acquire(_name: &str) -> std::io::Result<Option<Self>> {
        Ok(Some(Self {}))
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}
