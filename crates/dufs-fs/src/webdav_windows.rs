use crate::vfs::{is_trash_path, DufsVfs};
use dufs_core::{DufsError, RemoteEntry};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tiny_http::{Header, Request, Response, Server, StatusCode};
use tracing::{debug, info, warn};
use url::Url;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SHARE_NAME: &str = "LocalDrive";
const DISPLAY_LABEL: &str = "Local Drive";

const HREF_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?');

pub struct MountHandle {
    vfs: Arc<DufsVfs>,
    mount_point: PathBuf,
    port: u16,
    stop: Arc<AtomicBool>,
    mounted: bool,
}

impl MountHandle {
    pub fn mount(vfs: Arc<DufsVfs>, mount_point: &Path) -> anyhow::Result<Self> {
        let drive = normalize_windows_drive(mount_point);
        // Clean up any stale mapping on the same drive letter
        let _ = unmap_windows_drive(&drive);

        // Bind strictly to loopback 127.0.0.1 on an ephemeral port
        let server = Server::http("127.0.0.1:0")
            .map_err(|e| anyhow::anyhow!("启动本地 WebDAV 代理失败: {}", e))?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or_else(|| anyhow::anyhow!("无法获取本地代理端口"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let vfs_bg = vfs.clone();

        std::thread::spawn(move || {
            info!("Windows 本地 WebDAV 代理已启动: http://127.0.0.1:{}/{}", port, SHARE_NAME);
            while !stop_bg.load(Ordering::Relaxed) {
                match server.recv_timeout(Duration::from_millis(250)) {
                    Ok(Some(req)) => {
                        let vfs_req = vfs_bg.clone();
                        std::thread::spawn(move || handle_webdav_request(req, &vfs_req));
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        warn!("本地 WebDAV 代理接收错误: {}", e);
                        break;
                    }
                }
            }
        });

        // Map local loopback WebDAV under `/LocalDrive` so Explorer shows `Local Drive (Z:)` instead of `DavWWWRoot`
        let url = format!("http://127.0.0.1:{}/{}", port, SHARE_NAME);
        let status = Command::new("net")
            .args(["use", &drive, &url, "/persistent:no"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;

        if !status.success() {
            stop.store(true, Ordering::Relaxed);
            anyhow::bail!(
                "映射网络驱动器 {} 失败（请确认 Windows WebClient 服务已启用，或尝试更换盘符）",
                drive
            );
        }

        // Set friendly Explorer drive label so Explorer hides `\\127.0.0.1@<port>\DavWWWRoot`
        set_explorer_drive_label(&drive, port, DISPLAY_LABEL);

        info!("Windows 资源管理器盘符映射成功: {} -> {}", drive, url);
        Ok(Self {
            vfs,
            mount_point: PathBuf::from(drive),
            port,
            stop,
            mounted: true,
        })
    }

    pub fn vfs(&self) -> &Arc<DufsVfs> {
        &self.vfs
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn set_label(&self, label: &str) {
        let effective = if label.trim().is_empty() {
            DISPLAY_LABEL
        } else {
            label.trim()
        };
        let drive = self.mount_point.to_string_lossy();
        set_explorer_drive_label(&drive, self.port, effective);
    }

    pub fn unmount(mut self) {
        if self.mounted {
            self.mounted = false;
            let _ = unmap_windows_drive(&self.mount_point.to_string_lossy());
            clear_explorer_drive_label(self.port);
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        if self.mounted {
            self.mounted = false;
            let _ = unmap_windows_drive(&self.mount_point.to_string_lossy());
            clear_explorer_drive_label(self.port);
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

fn normalize_windows_drive(path: &Path) -> String {
    let s = path.to_string_lossy().trim().trim_end_matches('\\').to_string();
    if s.len() == 2 && s.ends_with(':') {
        s.to_ascii_uppercase()
    } else if s.len() == 1 && s.chars().next().unwrap().is_ascii_alphabetic() {
        format!("{}:", s.to_ascii_uppercase())
    } else {
        "Z:".to_string()
    }
}

fn unmap_windows_drive(drive: &str) -> std::io::Result<()> {
    let _ = Command::new("net")
        .args(["use", drive, "/delete", "/y"])
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    Ok(())
}

fn set_explorer_drive_label(drive: &str, port: u16, label: &str) {
    // 1. Official Windows Shell API: writes exact MountPoints2 key AND immediately refreshes Explorer
    //    so `(\\127.0.0.1@<port>\DavWWWRoot)` disappears and only `<label> (Z:)` is displayed.
    let drive_root = format!("{}\\", drive.trim_end_matches('\\'));
    let escaped_label = label.replace('\'', "''");
    let ps_script = format!(
        "$ns = (New-Object -ComObject Shell.Application).NameSpace('{}'); if ($ns) {{ $ns.Self.Name = '{}' }}",
        drive_root, escaped_label
    );
    let _ = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps_script])
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    // 2. Registry fallback under MountPoints2
    let keys = [
        format!(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\##127.0.0.1@{}#DavWWWRoot#{}",
            port, SHARE_NAME
        ),
        format!(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\##127.0.0.1@{}#{}",
            port, SHARE_NAME
        ),
    ];
    for key in &keys {
        let _ = Command::new("reg")
            .args([
                "add",
                key,
                "/v",
                "_LabelFromReg",
                "/t",
                "REG_SZ",
                "/d",
                label,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

fn clear_explorer_drive_label(port: u16) {
    let keys = [
        format!(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\##127.0.0.1@{}#DavWWWRoot#{}",
            port, SHARE_NAME
        ),
        format!(
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\##127.0.0.1@{}#{}",
            port, SHARE_NAME
        ),
    ];
    for key in &keys {
        let _ = Command::new("reg")
            .args(["delete", key, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

fn decode_req_path(raw_url: &str) -> String {
    let path_only = raw_url.split('?').next().unwrap_or("/");
    let decoded = percent_decode_str(path_only).decode_utf8_lossy().to_string();
    let trimmed = decoded.trim_matches('/');
    // Strip the virtual share prefix "/LocalDrive" if present
    let stripped = if trimmed.eq_ignore_ascii_case(SHARE_NAME) {
        ""
    } else if let Some(rest) = trimmed.strip_prefix(&format!("{}/", SHARE_NAME)) {
        rest
    } else {
        trimmed
    };
    if stripped.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stripped)
    }
}

fn header_value<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn handle_webdav_request(mut req: Request, vfs: &DufsVfs) {
    let method_str = req.method().as_str().to_ascii_uppercase();
    let logical_path = decode_req_path(req.url());
    debug!("win-dav {} {}", method_str, logical_path);

    if is_trash_path(&logical_path) && method_str != "OPTIONS" {
        let _ = req.respond(Response::empty(StatusCode(404)));
        return;
    }

    let client = vfs.client();

    match method_str.as_str() {
        "OPTIONS" => {
            let mut resp = Response::empty(StatusCode(200));
            resp.add_header(Header::from_bytes("DAV", "1, 2").unwrap());
            resp.add_header(
                Header::from_bytes(
                    "Allow",
                    "OPTIONS, GET, HEAD, PUT, DELETE, MKCOL, MOVE, COPY, PROPFIND, LOCK, UNLOCK",
                )
                .unwrap(),
            );
            resp.add_header(Header::from_bytes("MS-Author-Via", "DAV").unwrap());
            let _ = req.respond(resp);
        }
        "PROPFIND" => {
            let depth = header_value(&req, "Depth").unwrap_or("1");
            let entries_res: Result<Vec<RemoteEntry>, DufsError> = if depth == "0" {
                client.stat(&logical_path).map(|e| vec![e])
            } else {
                let self_entry = client.stat(&logical_path);
                let children = client.list_dir(&logical_path);
                match (self_entry, children) {
                    (Ok(root), Ok(mut list)) => {
                        let mut all = Vec::with_capacity(list.len() + 1);
                        all.push(root);
                        all.append(&mut list);
                        Ok(all)
                    }
                    (Err(e), _) | (_, Err(e)) => Err(e),
                }
            };

            match entries_res {
                Ok(entries) => {
                    let xml = render_multistatus_xml(&entries);
                    let mut resp = Response::from_string(xml).with_status_code(StatusCode(207));
                    resp.add_header(
                        Header::from_bytes("Content-Type", "application/xml; charset=utf-8")
                            .unwrap(),
                    );
                    let _ = req.respond(resp);
                }
                Err(e) => respond_error(req, &e),
            }
        }
        "HEAD" => match client.stat(&logical_path) {
            Ok(entry) => {
                let mut resp = Response::empty(StatusCode(200));
                resp.add_header(
                    Header::from_bytes("Content-Length", entry.size.to_string()).unwrap(),
                );
                resp.add_header(
                    Header::from_bytes("Last-Modified", httpdate::fmt_http_date(entry.modified))
                        .unwrap(),
                );
                let _ = req.respond(resp);
            }
            Err(e) => respond_error(req, &e),
        },
        "GET" => {
            let mut buf = Vec::new();
            match client.download_to_writer(&logical_path, &mut buf) {
                Ok(_) => {
                    let resp = Response::from_data(buf).with_status_code(StatusCode(200));
                    let _ = req.respond(resp);
                }
                Err(e) => respond_error(req, &e),
            }
        }
        "PUT" => {
            let Ok(mut temp) = tempfile::NamedTempFile::new() else {
                let _ = req.respond(Response::empty(StatusCode(500)));
                return;
            };
            if std::io::copy(req.as_reader(), temp.as_file_mut()).is_err() {
                let _ = req.respond(Response::empty(StatusCode(500)));
                return;
            }
            let _ = std::io::Write::flush(temp.as_file_mut());
            match client.upload_file(&logical_path, temp.path()) {
                Ok(()) => {
                    vfs.invalidate_cache();
                    let _ = req.respond(Response::empty(StatusCode(201)));
                }
                Err(e) => respond_error(req, &e),
            }
        }
        "MKCOL" => match client.mkdir(&logical_path) {
            Ok(()) => {
                vfs.invalidate_cache();
                let _ = req.respond(Response::empty(StatusCode(201)));
            }
            Err(e) => respond_error(req, &e),
        },
        "DELETE" => match client.delete(&logical_path) {
            Ok(()) => {
                vfs.invalidate_cache();
                let _ = req.respond(Response::empty(StatusCode(204)));
            }
            Err(e) => respond_error(req, &e),
        },
        "MOVE" => {
            let Some(dest_hdr) = header_value(&req, "Destination").map(|s| s.to_string()) else {
                let _ = req.respond(Response::empty(StatusCode(400)));
                return;
            };
            let dest_path = if let Ok(u) = Url::parse(&dest_hdr) {
                decode_req_path(u.path())
            } else {
                decode_req_path(&dest_hdr)
            };
            let overwrite = header_value(&req, "Overwrite")
                .map(|v| !v.eq_ignore_ascii_case("F"))
                .unwrap_or(true);
            match client.move_entry(&logical_path, &dest_path, overwrite) {
                Ok(()) => {
                    vfs.invalidate_cache();
                    let _ = req.respond(Response::empty(StatusCode(201)));
                }
                Err(e) => respond_error(req, &e),
            }
        }
        // Windows Explorer WebClient requires WebDAV Class 2 LOCK/UNLOCK responses for write operations
        "LOCK" => {
            let token = "opaquelocktoken:local-drive-local-lock";
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<D:prop xmlns:D="DAV:"><D:lockdiscovery><D:activelock>
<D:locktype><D:write/></D:locktype>
<D:lockscope><D:exclusive/></D:lockscope>
<D:depth>0</D:depth>
<D:timeout>Second-3600</D:timeout>
<D:locktoken><D:href>{}</D:href></D:locktoken>
</D:activelock></D:lockdiscovery></D:prop>"#,
                token
            );
            let mut resp = Response::from_string(xml).with_status_code(StatusCode(200));
            resp.add_header(
                Header::from_bytes("Content-Type", "application/xml; charset=utf-8").unwrap(),
            );
            resp.add_header(Header::from_bytes("Lock-Token", format!("<{}>", token)).unwrap());
            let _ = req.respond(resp);
        }
        "UNLOCK" => {
            let _ = req.respond(Response::empty(StatusCode(204)));
        }
        "PROPPATCH" => {
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:"><D:response><D:href>{}</D:href>
<D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat>
</D:response></D:multistatus>"#,
                encode_href(&logical_path, false)
            );
            let mut resp = Response::from_string(xml).with_status_code(StatusCode(207));
            resp.add_header(
                Header::from_bytes("Content-Type", "application/xml; charset=utf-8").unwrap(),
            );
            let _ = req.respond(resp);
        }
        _ => {
            let _ = req.respond(Response::empty(StatusCode(405)));
        }
    }
}

fn respond_error(req: Request, err: &DufsError) {
    let code = match err {
        DufsError::NotFound(_) => 404,
        DufsError::Unauthorized => 401,
        DufsError::Forbidden(_) => 403,
        DufsError::Conflict(_) => 409,
        DufsError::MethodNotAllowed(_) => 405,
        DufsError::Unavailable(_) => 503,
        _ => 502,
    };
    let _ = req.respond(Response::empty(StatusCode(code)));
}

fn encode_href(path: &str, is_dir: bool) -> String {
    let clean = path.trim_matches('/');
    let mut out = format!("/{}", SHARE_NAME);
    if clean.is_empty() {
        out.push('/');
        return out;
    }
    for seg in clean.split('/') {
        if seg.is_empty() {
            continue;
        }
        out.push('/');
        out.push_str(&utf8_percent_encode(seg, HREF_ENCODE_SET).to_string());
    }
    if is_dir && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn render_multistatus_xml(entries: &[RemoteEntry]) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#,
    );
    for e in entries {
        let href = encode_href(&e.path, e.is_dir);
        let modified = if e.modified == SystemTime::UNIX_EPOCH {
            httpdate::fmt_http_date(SystemTime::now())
        } else {
            httpdate::fmt_http_date(e.modified)
        };
        xml.push_str("<D:response><D:href>");
        xml.push_str(&href);
        xml.push_str("</D:href><D:propstat><D:prop>");
        if e.is_dir {
            xml.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
        } else {
            xml.push_str("<D:resourcetype/>");
            xml.push_str(&format!("<D:getcontentlength>{}</D:getcontentlength>", e.size));
        }
        xml.push_str(&format!("<D:getlastmodified>{}</D:getlastmodified>", modified));
        xml.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
    }
    xml.push_str("</D:multistatus>");
    xml
}
