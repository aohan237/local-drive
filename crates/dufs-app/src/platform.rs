use anyhow::Result;
use std::path::Path;

#[cfg(target_os = "linux")]
use crate::dolphin;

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
