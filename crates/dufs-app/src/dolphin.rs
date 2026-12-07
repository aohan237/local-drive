use anyhow::{Context, Result};
use directories::BaseDirs;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::info;

const PLACE_ID: &str = "local-drive-place";

fn user_places_path() -> Result<PathBuf> {
    let base = BaseDirs::new().context("无法获取用户主目录")?;
    Ok(base.data_local_dir().join("user-places.xbel"))
}

fn service_menu_path() -> Result<PathBuf> {
    let base = BaseDirs::new().context("无法获取用户主目录")?;
    Ok(base
        .data_local_dir()
        .join("kio")
        .join("servicemenus")
        .join("local-drive.desktop"))
}

/// Add or update the "Dufs 网盘" entry in Dolphin's Places sidebar (~/.local/share/user-places.xbel).
pub fn install_dolphin_places(mount_point: &Path, label: &str) -> Result<PathBuf> {
    let xbel_path = user_places_path()?;
    if let Some(parent) = xbel_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mount_str = mount_point.to_string_lossy();
    let href = format!("file://{}", xml_escape(&mount_str));
    let bookmark_block = format!(
        r#" <bookmark href="{href}">
  <title>{title}</title>
  <info>
   <metadata owner="http://freedesktop.org">
    <bookmark:icon name="folder-remote"/>
   </metadata>
   <metadata owner="http://www.kde.org">
    <ID>{id}</ID>
    <isSystemItem>false</isSystemItem>
   </metadata>
  </info>
 </bookmark>
"#,
        href = href,
        title = xml_escape(label),
        id = PLACE_ID,
    );

    let existing = if xbel_path.exists() {
        fs::read_to_string(&xbel_path)?
    } else {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE xbel>
<xbel xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks" xmlns:kdepriv="http://www.kde.org/kdepriv" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
</xbel>
"#
        .to_string()
    };

    let cleaned = remove_existing_bookmark(&existing);
    let updated = if let Some(idx) = cleaned.rfind("</xbel>") {
        format!("{}{}{}", &cleaned[..idx], bookmark_block, &cleaned[idx..])
    } else {
        format!("{}\n{}\n</xbel>\n", cleaned, bookmark_block)
    };

    fs::write(&xbel_path, updated)?;
    info!("已更新 Dolphin 侧边栏书签: {:?}", xbel_path);
    Ok(xbel_path)
}

/// Remove the "Dufs 网盘" bookmark from Dolphin's Places sidebar.
pub fn uninstall_dolphin_places() -> Result<()> {
    let xbel_path = user_places_path()?;
    if !xbel_path.exists() {
        return Ok(());
    }
    let existing = fs::read_to_string(&xbel_path)?;
    let cleaned = remove_existing_bookmark(&existing);
    fs::write(&xbel_path, cleaned)?;
    info!("已移除 Dolphin 侧边栏书签");
    Ok(())
}

fn remove_existing_bookmark(xml: &str) -> String {
    let marker = format!("<ID>{}</ID>", PLACE_ID);
    let Some(marker_pos) = xml.find(&marker) else {
        return xml.to_string();
    };
    let start = xml[..marker_pos].rfind("<bookmark").unwrap_or(0);
    // Include leading spaces on that line
    let line_start = xml[..start].rfind('\n').map(|i| i + 1).unwrap_or(start);
    let end_tag = "</bookmark>";
    let Some(rel_end) = xml[marker_pos..].find(end_tag) else {
        return xml.to_string();
    };
    let mut end = marker_pos + rel_end + end_tag.len();
    if xml[end..].starts_with('\n') {
        end += 1;
    }
    format!("{}{}", &xml[..line_start], &xml[end..])
}

/// Install a Dolphin right-click service menu for quick account management and cache refresh.
pub fn install_dolphin_service_menu(exe_path: &Path) -> Result<PathBuf> {
    let menu_path = service_menu_path()?;
    if let Some(parent) = menu_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let exe = exe_path.to_string_lossy();
    let content = format!(
        r#"[Desktop Entry]
Type=Service
MimeType=inode/directory;
Actions=DufsAccounts;DufsRefresh;
X-KDE-Submenu=Local Drive
Icon=folder-remote

[Desktop Action DufsAccounts]
Name=账号管理与切换
Icon=preferences-system-users
Exec="{exe}"

[Desktop Action DufsRefresh]
Name=刷新网盘目录缓存
Icon=view-refresh
Exec="{exe}" refresh
"#,
        exe = exe
    );

    fs::write(&menu_path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&menu_path, fs::Permissions::from_mode(0o755));
    }
    info!("已安装 Dolphin 右键服务菜单: {:?}", menu_path);
    Ok(menu_path)
}

pub fn uninstall_dolphin_service_menu() -> Result<()> {
    let menu_path = service_menu_path()?;
    if menu_path.exists() {
        fs::remove_file(&menu_path)?;
        info!("已移除 Dolphin 右键服务菜单");
    }
    Ok(())
}

/// Notify all open Dolphin / KDE windows via D-Bus KDirNotify to reload the mount directory immediately.
pub fn notify_dolphin_refresh(mount_point: &Path) {
    let url = format!("file://{}", mount_point.to_string_lossy());
    let _ = Command::new("dbus-send")
        .args([
            "--session",
            "--type=signal",
            "/KDirNotify",
            "org.kde.KDirNotify.FilesAdded",
            &format!("string:{}", url),
        ])
        .spawn();
}

/// Open the mounted directory in Dolphin (with fallback to kioclient / xdg-open).
pub fn open_in_dolphin(mount_point: &Path) -> Result<()> {
    if Command::new("dolphin").arg(mount_point).spawn().is_ok() {
        return Ok(());
    }
    if Command::new("kioclient")
        .arg("exec")
        .arg(mount_point)
        .spawn()
        .is_ok()
    {
        return Ok(());
    }
    Command::new("xdg-open")
        .arg(mount_point)
        .spawn()
        .context("无法启动 Dolphin 或默认文件管理器")?;
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
