use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use crate::dolphin;

/// Resolve the effective mount path for the current platform and account drive label.
/// On Linux & macOS, uses `<parent>/<drive_label>` (e.g. `~/bigdata`, or `~/LocalDrive` if blank).
/// If `<parent>/<drive_label>` already exists as a file or non-empty local folder (and is not
/// already our own mount), automatically falls back to `<parent>/<drive_label>_local_drive`.
pub fn resolve_mount_point(configured: &Path, drive_label: &str) -> PathBuf {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let sanitized: String = drive_label
            .trim()
            .chars()
            .map(|c| match c {
                '/' | ':' | '\0' => '_',
                other => other,
            })
            .collect();
        let folder_name = if sanitized.is_empty() || sanitized == "Local Drive" {
            "LocalDrive".to_string()
        } else {
            sanitized
        };
        if let Some(parent) = configured.parent() {
            let candidate = parent.join(&folder_name);
            if !is_conflicting_path(&candidate) {
                return candidate;
            }
            return parent.join(format!("{}_local_drive", folder_name));
        }
    }
    let _ = drive_label;
    configured.to_path_buf()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_conflicting_path(path: &Path) -> bool {
    // If already mounted by local-drive, reuse it (not a conflict)
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        let p_str = path.to_string_lossy();
        if mounts
            .lines()
            .any(|l| l.starts_with("local-drive ") && l.contains(&format!(" {} ", p_str)))
        {
            return false;
        }
    }

    match std::fs::symlink_metadata(path) {
        Err(e) => {
            // ENOENT (doesn't exist) or ENOTCONN (stale FUSE mount) -> not a conflict
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(107)
            {
                return false;
            }
            true
        }
        Ok(meta) => {
            if !meta.is_dir() {
                // Existing file or symlink -> conflict
                return true;
            }
            // Empty directory -> safe to reuse; non-empty directory -> conflict!
            match std::fs::read_dir(path) {
                Ok(mut it) => it.next().is_some(),
                Err(_) => true,
            }
        }
    }
}

pub fn file_manager_name() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "Dolphin"
    }
    #[cfg(target_os = "macos")]
    {
        "Finder"
    }
    #[cfg(target_os = "windows")]
    {
        "文件资源管理器"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        "文件管理器"
    }
}

pub fn install_file_manager_integration(
    mount_point: &Path,
    exe_path: &Path,
    label: &str,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let effective = if label.trim().is_empty() {
            "Local Drive"
        } else {
            label.trim()
        };
        let _ = dolphin::install_dolphin_places(mount_point, effective)?;
        let _ = dolphin::install_dolphin_service_menu(exe_path)?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mount_point, exe_path, label);
    }
    Ok(())
}

pub fn uninstall_file_manager_integration() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        dolphin::uninstall_dolphin_places()?;
        dolphin::uninstall_dolphin_service_menu()?;
    }
    Ok(())
}

pub fn open_in_file_manager(mount_point: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        dolphin::open_in_dolphin(mount_point)
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(mount_point)
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(mount_point)
            .spawn()?;
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = mount_point;
        anyhow::bail!("不支持的操作系统")
    }
}

pub fn notify_file_manager_refresh(mount_point: &Path) {
    #[cfg(target_os = "linux")]
    {
        dolphin::notify_dolphin_refresh(mount_point);
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            r#"tell application "Finder" to update (POSIX file "{}")"#,
            mount_point.to_string_lossy().replace('"', "\\\"")
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = mount_point;
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn resolves_remark_and_avoids_non_empty_conflict() {
        let base = std::env::temp_dir().join(format!("ld_mp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let configured = base.join("LocalDrive");

        // No conflict -> uses remark directly
        assert_eq!(resolve_mount_point(&configured, "bigdata"), base.join("bigdata"));

        // Non-empty existing directory -> falls back to `<remark>_local_drive`
        let conflict = base.join("work");
        std::fs::create_dir_all(&conflict).unwrap();
        std::fs::write(conflict.join("file.txt"), b"existing").unwrap();
        assert_eq!(
            resolve_mount_point(&configured, "work"),
            base.join("work_local_drive")
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
