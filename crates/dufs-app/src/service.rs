use anyhow::{Context, Result};
use directories::BaseDirs;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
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
        Ok(std::env::current_exe().unwrap_or_else(|_| {
            base.data_local_dir().join("local-drive").join("local-drive")
        }))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(std::env::current_exe().unwrap_or_else(|_| {
            base.data_local_dir()
                .join("local-drive")
                .join("local-drive.exe")
        }))
    }
}

pub fn is_autostart_enabled() -> bool {
    service_file_path().map(|p| p.exists()).unwrap_or(false)
}

pub fn is_service_active() -> bool {
    crate::ipc::is_daemon_running()
}

/// Spawn a detached background `local-drive mount` daemon process that survives GUI window close.
/// Uses `current_exe()` directly so macOS code signatures and Windows install paths remain intact.
pub fn spawn_mount_daemon() -> Result<()> {
    if crate::ipc::is_daemon_running() {
        return Ok(());
    }

    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let mut cmd = Command::new(&exe);
    cmd.arg("mount")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().context("启动后台挂载进程失败")?;

    // Wait up to 10s for the daemon to finish mounting and open its IPC endpoint
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if crate::ipc::is_daemon_running() {
            info!("后台挂载守护进程已就绪");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    anyhow::bail!("后台挂载超时，请查看日志排查原因")
}

/// Stop the running background mount daemon and forcefully clean up the mount point.
pub fn stop_mount_daemon() -> Result<()> {
    let mp = current_configured_mount_point();
    let _ = crate::ipc::send_command(&crate::ipc::IpcCommand::Quit);

    // Give the daemon a short moment to unmount cleanly
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && crate::ipc::is_daemon_running() {
        std::thread::sleep(Duration::from_millis(100));
    }

    #[cfg(target_os = "linux")]
    let _ = Command::new("systemctl")
        .args(["--user", "stop", SERVICE_NAME])
        .status();

    force_cleanup_mount(&mp);
    crate::ipc::cleanup_ipc_endpoint();
    Ok(())
}

/// Enable autostart on login ONLY — never stops or unmounts an already running drive.
pub fn enable_autostart() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let path = service_file_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(target_os = "linux")]
    {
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
            exe = exe.to_string_lossy()
        );
        fs::write(&path, unit)?;
        let _ = install_desktop_entry(&exe);
        let _ = crate::dolphin::install_dolphin_service_menu(&exe);
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        // Enable for next login without restarting/killing the currently running daemon
        let _ = Command::new("systemctl")
            .args(["--user", "enable", SERVICE_NAME])
            .status();
    }

    #[cfg(target_os = "macos")]
    {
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
            exe = exe.to_string_lossy()
        );
        fs::write(&path, plist)?;
    }

    #[cfg(target_os = "windows")]
    {
        let vbs = format!(
            "CreateObject(\"WScript.Shell\").Run \"\"\"{exe}\"\" mount\", 0, False\r\n",
            exe = exe.to_string_lossy()
        );
        fs::write(&path, vbs)?;
    }

    info!("已开启开机自动启动: {:?}", path);
    Ok(path)
}

/// Disable autostart on login ONLY — NEVER stops or unmounts the currently running drive!
pub fn disable_autostart() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", SERVICE_NAME])
            .status();
        let path = service_file_path()?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
    }

    #[cfg(target_os = "macos")]
    {
        let path = service_file_path()?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
    }

    #[cfg(target_os = "windows")]
    {
        let path = service_file_path()?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
    }

    info!("已取消开机自动启动（当前已连接的网盘保持运行）");
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install_desktop_entry(exe_path: &Path) -> Result<()> {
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
Icon=local-drive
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

fn force_cleanup_mount(mount_point: &Path) {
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
        let _ = fs::remove_dir(mount_point);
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
        let _ = fs::remove_dir(mount_point);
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

/// Complete clean uninstall: unpin sidebar, disable autostart, stop mount daemon,
/// force cleanup mountpoint, optionally purge saved accounts/passwords, and delete binary.
pub fn uninstall_everything(purge_config: bool) -> Result<()> {
    let mp = current_configured_mount_point();
    let _ = crate::platform::uninstall_file_manager_integration(Some(&mp));
    let _ = disable_autostart();
    let _ = stop_mount_daemon();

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

    #[cfg(target_os = "linux")]
    if let Ok(bin) = installed_binary_path() {
        if bin.exists() {
            let _ = fs::remove_file(&bin);
        }
    }

    info!("已完成 local-drive 卸载清理 (purge_config={})", purge_config);
    Ok(())
}
