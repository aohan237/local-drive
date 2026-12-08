use anyhow::{Context, Result};
use directories::BaseDirs;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tracing::info;

#[cfg(target_os = "linux")]
const SERVICE_NAME: &str = "local-drive.service";

#[cfg(target_os = "macos")]
const PLIST_LABEL: &str = "io.local-drive.mount";

#[cfg(target_os = "linux")]
pub fn service_file_path() -> Result<PathBuf> {
    let base = BaseDirs::new().context("无法获取用户配置目录")?;
    Ok(base
        .config_dir()
        .join("systemd")
        .join("user")
        .join(SERVICE_NAME))
}

#[cfg(target_os = "linux")]
fn desktop_entry_path() -> Result<PathBuf> {
    let base = BaseDirs::new().context("无法获取用户主目录")?;
    Ok(base
        .data_local_dir()
        .join("applications")
        .join("local-drive.desktop"))
}

#[cfg(target_os = "macos")]
pub fn service_file_path() -> Result<PathBuf> {
    let base = BaseDirs::new().context("无法获取用户主目录")?;
    Ok(base
        .home_dir()
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", PLIST_LABEL)))
}

#[cfg(target_os = "windows")]
pub fn service_file_path() -> Result<PathBuf> {
    let appdata = std::env::var("APPDATA").context("无法获取 APPDATA 目录")?;
    Ok(PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
        .join("local-drive.vbs"))
}

pub fn installed_binary_path() -> Result<PathBuf> {
    let base = BaseDirs::new().context("无法获取用户主目录")?;
    #[cfg(target_os = "linux")]
    {
        Ok(base.home_dir().join(".local").join("bin").join("local-drive"))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(base.data_local_dir().join("local-drive").join("local-drive"))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(base
            .data_local_dir()
            .join("local-drive")
            .join("local-drive.exe"))
    }
}

pub fn is_service_installed() -> bool {
    service_file_path().map(|p| p.exists()).unwrap_or(false)
}

/// If the background service is installed from an older binary, seamlessly upgrade it
/// to the currently running executable so fixes take effect immediately after app update.
pub fn upgrade_installed_service_if_needed() {
    if !is_service_installed() {
        return;
    }
    let (Ok(cur), Ok(target)) = (std::env::current_exe(), installed_binary_path()) else {
        return;
    };
    let same_path = fs::canonicalize(&cur).ok() == fs::canonicalize(&target).ok();
    if same_path {
        return;
    }
    let cur_len = fs::metadata(&cur).map(|m| m.len()).unwrap_or(0);
    let target_len = fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
    let cur_mtime = fs::metadata(&cur).and_then(|m| m.modified()).ok();
    let target_mtime = fs::metadata(&target).and_then(|m| m.modified()).ok();
    if cur_len != target_len || cur_mtime > target_mtime {
        info!("检测到新版本客户端，正在自动升级后台服务二进制");
        let _ = stop_user_service();
        let _ = install_user_service();
    }
}

pub fn is_service_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", SERVICE_NAME])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("launchctl")
            .args(["list", PLIST_LABEL])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "windows")]
    {
        crate::ipc::is_ipc_reachable()
    }
}

fn copy_self_to_installed_path() -> Result<PathBuf> {
    let current_exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let target_exe = installed_binary_path()?;
    if let Some(parent) = target_exe.parent() {
        fs::create_dir_all(parent)?;
    }
    let same_file = fs::canonicalize(&current_exe).ok() == fs::canonicalize(&target_exe).ok();
    if !same_file {
        let tmp_exe = target_exe.with_extension("tmp");
        fs::copy(&current_exe, &tmp_exe)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp_exe, fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_file(&target_exe);
        fs::rename(&tmp_exe, &target_exe)?;
    }
    Ok(target_exe)
}

#[cfg(target_os = "linux")]
pub fn install_desktop_entry(exe_path: &std::path::Path) -> Result<()> {
    let path = desktop_entry_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = format!(
        r#"[Desktop Entry]
Type=Application
Name=Local Drive
Comment=跨平台轻量文件浏览器挂载插件（支持 dufs / WebDAV）
Exec="{exe}"
Icon=folder-remote
Terminal=false
Categories=Network;FileTools;Utility;
"#,
        exe = exe_path.to_string_lossy()
    );
    fs::write(&path, content)?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn uninstall_desktop_entry() -> Result<()> {
    let path = desktop_entry_path()?;
    if path.exists() {
        fs::remove_file(&path)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn start_user_service() -> Result<()> {
    if !is_service_installed() {
        install_user_service()?;
        return Ok(());
    }
    let status = Command::new("systemctl")
        .args(["--user", "start", SERVICE_NAME])
        .status()?;
    if !status.success() {
        anyhow::bail!("启动后台服务失败");
    }
    Ok(())
}

fn force_cleanup_mount(mount_point: &std::path::Path) {
    #[cfg(target_os = "linux")]
    {
        let ok = Command::new("fusermount3")
            .args(["-uz"])
            .arg(mount_point)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let _ = Command::new("fusermount")
                .args(["-uz"])
                .arg(mount_point)
                .status();
        }
    }
    #[cfg(target_os = "macos")]
    {
        let ok = Command::new("umount")
            .args(["-f"])
            .arg(mount_point)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let _ = Command::new("diskutil")
                .args(["unmount", "force"])
                .arg(mount_point)
                .status();
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let drive = mount_point
            .to_string_lossy()
            .trim()
            .trim_end_matches('\\')
            .to_string();
        let _ = Command::new("net")
            .args(["use", &drive, "/delete", "/y"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

fn current_configured_mount_point() -> PathBuf {
    if let Ok(store) = dufs_core::AccountStore::load() {
        let raw = &store.config().mount_point;
        let label = store
            .active_account()
            .map(|a| a.drive_label())
            .unwrap_or("Local Drive");
        crate::platform::resolve_mount_point(raw, label)
    } else {
        dufs_core::accounts::default_mount_point()
    }
}

#[cfg(target_os = "linux")]
pub fn stop_user_service() -> Result<()> {
    let mp = current_configured_mount_point();
    let _ = crate::ipc::send_command(&crate::ipc::IpcCommand::Quit);
    let _ = Command::new("systemctl")
        .args(["--user", "stop", SERVICE_NAME])
        .status();
    force_cleanup_mount(&mp);
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_user_service() -> Result<PathBuf> {
    let target_exe = copy_self_to_installed_path()?;
    let unit_path = service_file_path()?;
    if let Some(parent) = unit_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let unit = format!(
        r#"[Unit]
Description=Local Drive Background Mount Service
After=network-online.target graphical-session.target

[Service]
Type=simple
ExecStart="{exe}" mount
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"#,
        exe = target_exe.to_string_lossy()
    );

    fs::write(&unit_path, unit)?;
    let _ = install_desktop_entry(&target_exe);
    let _ = crate::dolphin::install_dolphin_service_menu(&target_exe);
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let _ = Command::new("systemctl")
        .args(["--user", "enable", "--now", SERVICE_NAME])
        .status();

    info!("已安装并启动 Linux systemd 后台服务: {:?}", unit_path);
    Ok(unit_path)
}

#[cfg(target_os = "linux")]
pub fn uninstall_user_service() -> Result<()> {
    let _ = stop_user_service();
    let _ = Command::new("systemctl")
        .args(["--user", "disable", "--now", SERVICE_NAME])
        .status();
    let unit_path = service_file_path()?;
    if unit_path.exists() {
        fs::remove_file(&unit_path)?;
    }
    let _ = Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    info!("已卸载 Linux systemd 后台服务");
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn start_user_service() -> Result<()> {
    let plist_path = service_file_path()?;
    if !plist_path.exists() {
        install_user_service()?;
        return Ok(());
    }
    let _ = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist_path)
        .status();
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn stop_user_service() -> Result<()> {
    let mp = current_configured_mount_point();
    let _ = crate::ipc::send_command(&crate::ipc::IpcCommand::Quit);
    let plist_path = service_file_path()?;
    if plist_path.exists() {
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&plist_path)
            .status();
    }
    force_cleanup_mount(&mp);
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn install_user_service() -> Result<PathBuf> {
    let target_exe = copy_self_to_installed_path()?;
    let plist_path = service_file_path()?;
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>mount</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
</dict>
</plist>
"#,
        label = PLIST_LABEL,
        exe = target_exe.to_string_lossy()
    );

    fs::write(&plist_path, plist)?;
    let _ = Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(&plist_path)
        .status();
    let _ = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(&plist_path)
        .status();

    info!("已安装并启动 macOS LaunchAgent 后台服务: {:?}", plist_path);
    Ok(plist_path)
}

#[cfg(target_os = "macos")]
pub fn uninstall_user_service() -> Result<()> {
    let _ = stop_user_service();
    let plist_path = service_file_path()?;
    if plist_path.exists() {
        fs::remove_file(&plist_path)?;
    }
    info!("已卸载 macOS LaunchAgent 后台服务");
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn start_user_service() -> Result<()> {
    let vbs_path = service_file_path()?;
    if !vbs_path.exists() {
        install_user_service()?;
        return Ok(());
    }
    let _ = Command::new("wscript.exe").arg(&vbs_path).spawn();
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn stop_user_service() -> Result<()> {
    let mp = current_configured_mount_point();
    let _ = crate::ipc::send_command(&crate::ipc::IpcCommand::Quit);
    force_cleanup_mount(&mp);
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn install_user_service() -> Result<PathBuf> {
    let target_exe = copy_self_to_installed_path()?;
    let vbs_path = service_file_path()?;
    if let Some(parent) = vbs_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let vbs = format!(
        "CreateObject(\"WScript.Shell\").Run \"\"\"{exe}\"\" mount\", 0, False\r\n",
        exe = target_exe.to_string_lossy()
    );
    fs::write(&vbs_path, vbs)?;
    let _ = Command::new("wscript.exe").arg(&vbs_path).spawn();

    info!("已安装并启动 Windows 开机后台静默服务: {:?}", vbs_path);
    Ok(vbs_path)
}

#[cfg(target_os = "windows")]
pub fn uninstall_user_service() -> Result<()> {
    let _ = stop_user_service();
    let vbs_path = service_file_path()?;
    if vbs_path.exists() {
        fs::remove_file(&vbs_path)?;
    }
    info!("已卸载 Windows 开机后台静默服务");
    Ok(())
}

/// Complete clean uninstall: stop background service, unmount, remove file manager integration,
/// remove start menu / autostart entries, optionally purge saved accounts/passwords, and delete binary.
pub fn uninstall_everything(purge_config: bool) -> Result<()> {
    let mp = current_configured_mount_point();
    let _ = crate::platform::uninstall_file_manager_integration(Some(&mp));
    let _ = uninstall_user_service();
    force_cleanup_mount(&mp);

    #[cfg(target_os = "linux")]
    let _ = uninstall_desktop_entry();

    if purge_config {
        if let Ok(mut store) = dufs_core::AccountStore::load() {
            let ids: Vec<String> = store.list_accounts().iter().map(|a| a.id.clone()).collect();
            for id in ids {
                let _ = store.remove_account(&id);
            }
        }
        if let Ok(dir) = dufs_core::accounts::config_dir() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    if let Ok(bin) = installed_binary_path() {
        if bin.exists() {
            let _ = fs::remove_file(&bin);
        }
    }

    info!("已完成 local-drive 卸载清理 (purge_config={})", purge_config);
    Ok(())
}
