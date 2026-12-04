use std::path::{Path, PathBuf};

/// Return the Agent Island data directory.
/// Respects `AGENT_ISLAND_HOME` so tests and custom setups stay completely isolated.
pub fn island_home() -> PathBuf {
    if let Ok(custom) = std::env::var("AGENT_ISLAND_HOME") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".agent-island")
}

/// Normalize Windows or WSL paths into a canonical lowercase forward-slash key for matching.
///
/// Examples:
/// - `C:\Users\alice\Code\Billing\` -> `c:/users/alice/code/billing`
/// - `\\?\C:\Users\alice\Code\Billing` -> `c:/users/alice/code/billing`
/// - `/mnt/c/Users/alice/Code/Billing` -> `c:/users/alice/code/billing`
/// - `~/code/billing` -> normalized against home dir if available
pub fn normalize_path_key(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim_matches('\'').to_string();
    if s.is_empty() {
        return String::new();
    }

    // Strip Windows extended-length prefix \\?\ or //?/
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }

    // Expand leading ~
    if s == "~" || s.starts_with("~/") || s.starts_with("~\\") {
        if let Some(home) = dirs::home_dir() {
            let suffix = s.trim_start_matches('~').trim_start_matches(['/', '\\']);
            let joined = if suffix.is_empty() {
                home
            } else {
                home.join(suffix)
            };
            s = joined.to_string_lossy().to_string();
        }
    }

    // Replace backslashes with forward slashes
    s = s.replace('\\', "/");

    // Convert WSL mount paths: /mnt/d/foo -> d:/foo
    if let Some(rest) = s.strip_prefix("/mnt/") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'/' {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            s = format!("{}:/{}", drive, &rest[2..]);
        } else if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            s = format!("{}:/", drive);
        }
    }

    // Collapse repeated slashes (preserve leading // for UNC if ever present)
    while s.contains("//") && !s.starts_with("//") {
        s = s.replace("//", "/");
    }

    // Trim trailing slash unless root like "c:/" or "/"
    while s.len() > 1 && s.ends_with('/') {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }

    // On Windows (and for cross-WSL matching against Windows drives), drive paths are case-insensitive
    if s.len() >= 2 && s.as_bytes()[1] == b':' {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Convert a Windows path into its WSL `/mnt/<drive>/...` equivalent when applicable.
pub fn to_wsl_path(raw: &str) -> Option<String> {
    let key = normalize_path_key(raw);
    let bytes = key.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = bytes[0] as char;
        let rest = key[2..].trim_start_matches('/');
        if rest.is_empty() {
            Some(format!("/mnt/{}", drive))
        } else {
            Some(format!("/mnt/{}/{}", drive, rest))
        }
    } else {
        None
    }
}

/// Check if `candidate` path is equal to or inside `project_root`.
pub fn is_same_or_subpath(project_root: &str, candidate: &str) -> bool {
    let root = normalize_path_key(project_root);
    let cand = normalize_path_key(candidate);
    if root.is_empty() || cand.is_empty() {
        return false;
    }
    if root == cand {
        return true;
    }
    let prefix = if root.ends_with('/') {
        root
    } else {
        format!("{}/", root)
    };
    cand.starts_with(&prefix)
}

/// Format a path nicely for display (shorten user home to `~`).
/// Safe for arbitrary UTF-8 / CJK paths, trailing slashes, and WSL paths (never panics on byte boundaries).
pub fn display_path(raw: &str) -> String {
    let cleaned = raw.trim().replace('\\', "/");
    let trimmed = if cleaned.len() > 3 && cleaned.ends_with('/') {
        cleaned.trim_end_matches('/')
    } else {
        cleaned.as_str()
    };
    if let Some(home) = dirs::home_dir() {
        let home_norm = normalize_path_key(&home.to_string_lossy());
        let cleaned_norm = normalize_path_key(trimmed);
        if cleaned_norm == home_norm {
            return "~".to_string();
        }
        let prefix = format!("{}/", home_norm);
        if let Some(rest) = cleaned_norm.strip_prefix(&prefix) {
            return format!("~/{}", rest);
        }
    }
    trimmed.to_string()
}

/// True atomic file write on Windows (`MoveFileExW` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`)
/// using a unique temp filename (PID + UUID) so concurrent writes never collide and target is never deleted first.
pub fn write_file_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string()),
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, content)?;

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src_w: Vec<u16> = tmp_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        std::fs::rename(&tmp_path, path)
    }
}

/// Encode a filesystem path using Claude Code's project folder convention.
/// Example: `C:\Users\alice\Desktop\foo` -> `C--Users-alice-Desktop-foo`
pub fn claude_project_dir_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.chars()
        .map(|c| match c {
            ':' | '\\' | '/' | ' ' | '.' => '-',
            other => other,
        })
        .collect()
}

/// Extract a short description from a repository's README (first non-empty heading or line).
pub fn infer_project_desc(dir: &Path) -> String {
    let candidates = ["README.md", "readme.md", "README.zh.md", "README.txt"];
    for name in candidates {
        let p = dir.join(name);
        if let Ok(text) = std::fs::read_to_string(&p) {
            let clean_text = text.trim_start_matches('\u{FEFF}');
            for line in clean_text.lines() {
                let t = line.trim().trim_start_matches('\u{FEFF}').trim_start_matches('#').trim();
                if t.is_empty()
                    || t.starts_with("![")
                    || t.starts_with("[![")
                    || t.starts_with('<')
                    || t.starts_with("---")
                {
                    continue;
                }
                let short: String = t.chars().take(18).collect();
                return short;
            }
        }
    }
    String::new()
}

/// Extract default project name from directory basename.
pub fn infer_project_name(dir: &Path) -> String {
    dir.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "project".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_and_wsl_equivalently() {
        let win = normalize_path_key(r"D:\Billing-App\");
        let wsl = normalize_path_key("/mnt/d/Billing-App");
        let unc = normalize_path_key(r"\\?\D:\Billing-App");
        assert_eq!(win, "d:/billing-app");
        assert_eq!(win, wsl);
        assert_eq!(win, unc);
    }

    #[test]
    fn subpath_matching_respects_directory_boundaries() {
        assert!(is_same_or_subpath(r"D:\Studio", r"D:\Studio\projects\atlas"));
        assert!(is_same_or_subpath(r"D:\Studio", "/mnt/d/Studio/repo"));
        assert!(!is_same_or_subpath(r"D:\Studio", r"D:\Studio-review"));
    }

    #[test]
    fn wsl_conversion_works() {
        assert_eq!(
            to_wsl_path(r"C:\Users\alice\code\billing"),
            Some("/mnt/c/users/alice/code/billing".to_string())
        );
    }

    #[test]
    fn display_path_handles_cjk_and_trailing_slashes_without_panicking() {
        let p = display_path(r"C:\Users\alice\中文项目\灵动岛\");
        assert!(!p.is_empty());
        assert!(!p.ends_with('/'));
        let wsl = display_path("/mnt/d/中文目录/测试/");
        assert!(!wsl.is_empty());
    }
}
