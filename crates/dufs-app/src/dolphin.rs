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

    let cleaned = remove_existing_bookmark(&existing, Some(&href));
    let updated = if let Some(idx) = cleaned.rfind("</xbel>") {
        format!("{}{}{}", &cleaned[..idx], bookmark_block, &cleaned[idx..])
    } else {
        format!("{}\n{}\n</xbel>\n", cleaned, bookmark_block)
    };

    fs::write(&xbel_path, updated)?;
    info!("已更新 Dolphin 侧边栏书签 ({}): {:?}", label, xbel_path);
    Ok(xbel_path)
}

/// Remove the Local Drive bookmark from Dolphin's Places sidebar.
pub fn uninstall_dolphin_places() -> Result<()> {
    let xbel_path = user_places_path()?;
    if !xbel_path.exists() {
        return Ok(());
    }
    let existing = fs::read_to_string(&xbel_path)?;
    let cleaned = remove_existing_bookmark(&existing, None);
    fs::write(&xbel_path, cleaned)?;
    info!("已移除 Dolphin 侧边栏书签");
    Ok(())
}

/// Safely remove any existing `<bookmark href="...">...</bookmark>` block owned by Local Drive
/// (matching either our `<ID>` marker or the exact `href`), balancing nested `<bookmark ` tags
/// so even previously corrupted/nested blocks are cleaned up completely.
fn remove_existing_bookmark(xml: &str, match_href: Option<&str>) -> String {
    let id_marker = format!("<ID>{}</ID>", PLACE_ID);
    let href_marker = match_href.map(|h| format!("href=\"{}\"", h));

    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;

    while let Some(rel_start) = xml[pos..].find("<bookmark ") {
        let tag_start = pos + rel_start;
        let line_start = xml[pos..tag_start]
            .rfind('\n')
            .map(|i| pos + i + 1)
            .unwrap_or(tag_start);

        // Find matching closing `</bookmark>` respecting nesting depth
        let mut depth: usize = 1;
        let mut scan = tag_start + "<bookmark ".len();
        let mut block_end = None;
        while depth > 0 && scan < xml.len() {
            let next_open = xml[scan..].find("<bookmark ");
            let next_close = xml[scan..].find("</bookmark>");
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    scan += o + "<bookmark ".len();
                }
                (_, Some(c)) => {
                    depth -= 1;
                    scan += c + "</bookmark>".len();
                    if depth == 0 {
                        block_end = Some(scan);
                    }
                }
                _ => break,
            }
        }

        let Some(mut end) = block_end else {
            break;
        };
        if xml[end..].starts_with('\n') {
            end += 1;
        }

        let block = &xml[line_start..end];
        let is_ours = block.contains(&id_marker)
            || href_marker
                .as_deref()
                .map(|hm| block.contains(hm))
                .unwrap_or(false);

        if is_ours {
            out.push_str(&xml[pos..line_start]);
        } else {
            out.push_str(&xml[pos..end]);
        }
        pos = end;
    }

    out.push_str(&xml[pos..]);
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_bookmark_cleanly_without_matching_bookmark_icon() {
        let sample = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel>
 <bookmark href="file:///home/user/LocalDrive">
  <title>Local Drive</title>
  <info>
   <metadata owner="http://freedesktop.org">
    <bookmark:icon name="folder-remote"/>
   </metadata>
   <metadata owner="http://www.kde.org">
    <ID>local-drive-place</ID>
    <isSystemItem>false</isSystemItem>
   </metadata>
  </info>
 </bookmark>
</xbel>
"#;
        let cleaned = remove_existing_bookmark(sample, Some("file:///home/user/LocalDrive"));
        assert!(!cleaned.contains("LocalDrive"));
        assert!(!cleaned.contains("folder-remote"));
        assert!(cleaned.contains("<xbel>"));
        assert!(cleaned.contains("</xbel>"));
    }
}
