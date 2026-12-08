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
            if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(107) {
                return false;
            }
            true
        }
        Ok(meta) => {
            if !meta.is_dir() {
                return true;
            }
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
    #[cfg(target_os = "macos")]
    {
        let _ = (exe_path, label);
        macos_sidebar::add_favorite(mount_point);
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (exe_path, label);
        windows_sidebar::pin_quick_access(mount_point);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (mount_point, exe_path, label);
    }
    Ok(())
}

pub fn uninstall_file_manager_integration(mount_point: Option<&Path>) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = mount_point;
        dolphin::uninstall_dolphin_places()?;
        dolphin::uninstall_dolphin_service_menu()?;
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(mp) = mount_point {
            macos_sidebar::remove_favorite(mp);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(mp) = mount_point {
            windows_sidebar::unpin_quick_access(mp);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = mount_point;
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

#[cfg(target_os = "windows")]
mod windows_sidebar {
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn drive_root(mount_point: &Path) -> String {
        let s = mount_point
            .to_string_lossy()
            .trim()
            .trim_end_matches('\\')
            .to_string();
        if s.len() == 2 && s.ends_with(':') {
            format!("{}\\", s)
        } else {
            s
        }
    }

    /// Pin the mapped drive (e.g. `Z:\`) to Windows Explorer Quick Access (快速访问) if not already pinned.
    pub fn pin_quick_access(mount_point: &Path) {
        let target = drive_root(mount_point).replace('\'', "''");
        let ps = format!(
            "$shell = New-Object -ComObject Shell.Application; \
             $qa = $shell.Namespace('shell:::{{679f85cb-0220-4080-b29b-5540cc05aab6}}'); \
             $exists = $false; \
             if ($qa) {{ foreach ($i in $qa.Items()) {{ if ($i.Path -ieq '{0}' -or ($i.Path + '\\') -ieq '{0}') {{ $exists = $true }} }} }}; \
             if (-not $exists) {{ $ns = $shell.Namespace('{0}'); if ($ns) {{ $ns.Self.InvokeVerb('pintohome') }} }}",
            target
        );
        let _ = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &ps,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    /// Remove the mapped drive from Windows Explorer Quick Access (快速访问).
    pub fn unpin_quick_access(mount_point: &Path) {
        let target = drive_root(mount_point).replace('\'', "''");
        let ps = format!(
            "$shell = New-Object -ComObject Shell.Application; \
             $qa = $shell.Namespace('shell:::{{679f85cb-0220-4080-b29b-5540cc05aab6}}'); \
             if ($qa) {{ foreach ($i in $qa.Items()) {{ if ($i.Path -ieq '{0}' -or ($i.Path + '\\') -ieq '{0}') {{ $i.InvokeVerb('unpinfromhome') }} }} }}",
            target
        );
        let _ = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &ps,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

#[cfg(target_os = "macos")]
mod macos_sidebar {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::path::Path;
    use tracing::debug;

    type CFRef = *const c_void;
    type CFIndex = isize;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_URL_POSIX_PATH_STYLE: CFIndex = 0;

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    const RTLD_LAZY: c_int = 1;

    struct MacApis {
        cf_string_create: unsafe extern "C" fn(CFRef, *const c_char, u32) -> CFRef,
        cf_url_create_path: unsafe extern "C" fn(CFRef, CFRef, CFIndex, u8) -> CFRef,
        cf_url_copy_fs_path: unsafe extern "C" fn(CFRef, CFIndex) -> CFRef,
        cf_string_get_cstr: unsafe extern "C" fn(CFRef, *mut c_char, CFIndex, u32) -> u8,
        cf_array_get_count: unsafe extern "C" fn(CFRef) -> CFIndex,
        cf_array_get_value: unsafe extern "C" fn(CFRef, CFIndex) -> CFRef,
        cf_release: unsafe extern "C" fn(CFRef),
        ls_create: unsafe extern "C" fn(CFRef, CFRef, CFRef) -> CFRef,
        ls_copy_snapshot: unsafe extern "C" fn(CFRef, *mut u32) -> CFRef,
        ls_item_copy_url: unsafe extern "C" fn(CFRef, u32, *mut CFRef) -> CFRef,
        ls_insert_url: unsafe extern "C" fn(CFRef, CFRef, CFRef, CFRef, CFRef, CFRef, CFRef) -> CFRef,
        ls_remove_item: unsafe extern "C" fn(CFRef, CFRef) -> i32,
        item_before_first: CFRef,
    }

    unsafe fn load_apis() -> Option<MacApis> {
        let cf_path = CString::new("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation").ok()?;
        let cs_path = CString::new("/System/Library/Frameworks/CoreServices.framework/CoreServices").ok()?;
        let cf = dlopen(cf_path.as_ptr(), RTLD_LAZY);
        let cs = dlopen(cs_path.as_ptr(), RTLD_LAZY);
        if cf.is_null() || cs.is_null() {
            return None;
        }

        macro_rules! sym {
            ($lib:expr, $name:literal) => {{
                let c = CString::new($name).ok()?;
                let ptr = dlsym($lib, c.as_ptr());
                if ptr.is_null() {
                    return None;
                }
                std::mem::transmute(ptr)
            }};
        }

        let before_first_sym: *const CFRef = sym!(cs, "kLSSharedFileListItemBeforeFirst");
        if before_first_sym.is_null() {
            return None;
        }

        Some(MacApis {
            cf_string_create: sym!(cf, "CFStringCreateWithCString"),
            cf_url_create_path: sym!(cf, "CFURLCreateWithFileSystemPath"),
            cf_url_copy_fs_path: sym!(cf, "CFURLCopyFileSystemPath"),
            cf_string_get_cstr: sym!(cf, "CFStringGetCString"),
            cf_array_get_count: sym!(cf, "CFArrayGetCount"),
            cf_array_get_value: sym!(cf, "CFArrayGetValueAtIndex"),
            cf_release: sym!(cf, "CFRelease"),
            ls_create: sym!(cs, "LSSharedFileListCreate"),
            ls_copy_snapshot: sym!(cs, "LSSharedFileListCopySnapshot"),
            ls_item_copy_url: sym!(cs, "LSSharedFileListItemCopyResolvedURL"),
            ls_insert_url: sym!(cs, "LSSharedFileListInsertItemURL"),
            ls_remove_item: sym!(cs, "LSSharedFileListItemRemove"),
            item_before_first: *before_first_sym,
        })
    }

    unsafe fn cf_url_to_string(api: &MacApis, url: CFRef) -> Option<String> {
        let path_cf = (api.cf_url_copy_fs_path)(url, K_CF_URL_POSIX_PATH_STYLE);
        if path_cf.is_null() {
            return None;
        }
        let mut buf = vec![0u8; 4096];
        let ok = (api.cf_string_get_cstr)(
            path_cf,
            buf.as_mut_ptr() as *mut c_char,
            buf.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
        );
        (api.cf_release)(path_cf);
        if ok == 0 {
            return None;
        }
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..nul].to_vec()).ok()
    }

    /// Add `mount_point` to macOS Finder Favorites (个人收藏) sidebar if not already present.
    pub fn add_favorite(mount_point: &Path) {
        unsafe {
            let Some(api) = load_apis() else {
                debug!("macOS LSSharedFileList API 不可用，跳过添加到 Finder 个人收藏");
                return;
            };
            let target_str = mount_point.to_string_lossy().trim_end_matches('/').to_string();
            let Ok(list_name_c) = CString::new("com.apple.LSSharedFileList.FavoriteItems") else {
                return;
            };
            let Ok(path_c) = CString::new(target_str.as_str()) else {
                return;
            };

            let list_type = (api.cf_string_create)(
                std::ptr::null(),
                list_name_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let list = (api.ls_create)(std::ptr::null(), list_type, std::ptr::null());
            (api.cf_release)(list_type);
            if list.is_null() {
                return;
            }

            // Check if already present
            let mut seed: u32 = 0;
            let snapshot = (api.ls_copy_snapshot)(list, &mut seed);
            let mut already_exists = false;
            if !snapshot.is_null() {
                let count = (api.cf_array_get_count)(snapshot);
                for i in 0..count {
                    let item = (api.cf_array_get_value)(snapshot, i);
                    let url = (api.ls_item_copy_url)(item, 0, std::ptr::null_mut());
                    if !url.is_null() {
                        if let Some(p) = cf_url_to_string(&api, url) {
                            if p.trim_end_matches('/') == target_str {
                                already_exists = true;
                            }
                        }
                        (api.cf_release)(url);
                    }
                    if already_exists {
                        break;
                    }
                }
                (api.cf_release)(snapshot);
            }

            if !already_exists {
                let cf_path = (api.cf_string_create)(
                    std::ptr::null(),
                    path_c.as_ptr(),
                    K_CF_STRING_ENCODING_UTF8,
                );
                let cf_url = (api.cf_url_create_path)(
                    std::ptr::null(),
                    cf_path,
                    K_CF_URL_POSIX_PATH_STYLE,
                    1,
                );
                (api.cf_release)(cf_path);
                if !cf_url.is_null() {
                    let inserted = (api.ls_insert_url)(
                        list,
                        api.item_before_first,
                        std::ptr::null(),
                        std::ptr::null(),
                        cf_url,
                        std::ptr::null(),
                        std::ptr::null(),
                    );
                    if !inserted.is_null() {
                        (api.cf_release)(inserted);
                    }
                    (api.cf_release)(cf_url);
                }
            }

            (api.cf_release)(list);
        }
    }

    /// Remove `mount_point` from macOS Finder Favorites (个人收藏) sidebar.
    pub fn remove_favorite(mount_point: &Path) {
        unsafe {
            let Some(api) = load_apis() else {
                return;
            };
            let target_str = mount_point.to_string_lossy().trim_end_matches('/').to_string();
            let Ok(list_name_c) = CString::new("com.apple.LSSharedFileList.FavoriteItems") else {
                return;
            };

            let list_type = (api.cf_string_create)(
                std::ptr::null(),
                list_name_c.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let list = (api.ls_create)(std::ptr::null(), list_type, std::ptr::null());
            (api.cf_release)(list_type);
            if list.is_null() {
                return;
            }

            let mut seed: u32 = 0;
            let snapshot = (api.ls_copy_snapshot)(list, &mut seed);
            if !snapshot.is_null() {
                let count = (api.cf_array_get_count)(snapshot);
                for i in 0..count {
                    let item = (api.cf_array_get_value)(snapshot, i);
                    let url = (api.ls_item_copy_url)(item, 0, std::ptr::null_mut());
                    if !url.is_null() {
                        if let Some(p) = cf_url_to_string(&api, url) {
                            if p.trim_end_matches('/') == target_str {
                                let _ = (api.ls_remove_item)(list, item);
                            }
                        }
                        (api.cf_release)(url);
                    }
                }
                (api.cf_release)(snapshot);
            }

            (api.cf_release)(list);
        }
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
