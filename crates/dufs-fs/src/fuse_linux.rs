use crate::vfs::{DufsVfs, NodeMeta, ROOT_INO};
use directories::BaseDirs;
use dufs_core::DufsError;
use fuser::{
    BackgroundSession, FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    TimeOrNow,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{debug, error, info};

const KERNEL_TTL: Duration = Duration::from_secs(1);
const VIEW_INO_BASE: u64 = 1 << 58;
const VIEW_FH_BASE: u64 = 1 << 58;

/// Local overlay store for KDE Dolphin `.directory` view-properties files.
/// - Inherits the user's Dolphin global view defaults (`~/.local/share/dolphin/view_properties/global/.directory`)
///   so opening Local Drive immediately uses the user's preferred view mode (e.g. Details view, sort order).
/// - Persists per-folder view changes locally under `~/.local/share/local-drive/dolphin-views/`
///   and supports KDE's `QSaveFile` atomic write (`.directory.XXXXXX` -> `.directory`) without ever uploading
///   `.directory` junk files to the remote server.
struct DolphinViewStore {
    base_dir: PathBuf,
    global_default_path: Option<PathBuf>,
    next_ino: u64,
    next_fh: u64,
    key_to_ino: HashMap<(String, String), u64>,
    ino_to_key: HashMap<u64, (String, String)>,
    temp_files: HashMap<(String, String), Vec<u8>>,
    open_handles: HashMap<u64, (u64, Vec<u8>, bool)>,
}

impl DolphinViewStore {
    fn new() -> Self {
        let (base_dir, global_default_path) = if let Some(base) = BaseDirs::new() {
            let local_data = base.data_local_dir();
            (
                local_data.join("local-drive").join("dolphin-views"),
                Some(
                    local_data
                        .join("dolphin")
                        .join("view_properties")
                        .join("global")
                        .join(".directory"),
                ),
            )
        } else {
            (std::env::temp_dir().join("local-drive-dolphin-views"), None)
        };
        let _ = fs::create_dir_all(&base_dir);
        Self {
            base_dir,
            global_default_path,
            next_ino: VIEW_INO_BASE,
            next_fh: VIEW_FH_BASE,
            key_to_ino: HashMap::new(),
            ino_to_key: HashMap::new(),
            temp_files: HashMap::new(),
            open_handles: HashMap::new(),
        }
    }

    fn is_view_name(name: &str) -> bool {
        name == ".directory" || name.starts_with(".directory.")
    }

    fn is_view_ino(ino: u64) -> bool {
        ino >= VIEW_INO_BASE
    }

    fn is_view_fh(fh: u64) -> bool {
        fh >= VIEW_FH_BASE
    }

    fn storage_path_for(&self, parent_path: &str) -> PathBuf {
        // Stable, filesystem-safe filename derived from logical remote path
        let clean = parent_path.trim_matches('/');
        let encoded = if clean.is_empty() {
            "root".to_string()
        } else {
            clean
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
                        (b as char).to_string()
                    } else {
                        format!("_{:02x}", b)
                    }
                })
                .collect::<String>()
        };
        self.base_dir.join(format!("{}.directory", encoded))
    }

    fn read_bytes(&self, parent_path: &str, name: &str) -> Option<Vec<u8>> {
        if name != ".directory" {
            return self
                .temp_files
                .get(&(parent_path.to_string(), name.to_string()))
                .cloned();
        }
        let local_path = self.storage_path_for(parent_path);
        if let Ok(bytes) = fs::read(&local_path) {
            return Some(bytes);
        }
        if let Some(ref global) = self.global_default_path {
            if let Ok(bytes) = fs::read(global) {
                return Some(bytes);
            }
        }
        None
    }

    fn write_bytes(&mut self, parent_path: &str, name: &str, data: &[u8]) {
        if name == ".directory" {
            let local_path = self.storage_path_for(parent_path);
            let _ = fs::create_dir_all(&self.base_dir);
            let _ = fs::write(local_path, data);
        } else {
            self.temp_files
                .insert((parent_path.to_string(), name.to_string()), data.to_vec());
        }
    }

    fn get_or_alloc_ino(&mut self, parent_path: &str, name: &str) -> u64 {
        let key = (parent_path.to_string(), name.to_string());
        if let Some(&ino) = self.key_to_ino.get(&key) {
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino += 1;
        self.key_to_ino.insert(key.clone(), ino);
        self.ino_to_key.insert(ino, key);
        ino
    }

    fn lookup(&mut self, parent_path: &str, name: &str) -> Option<(u64, u64)> {
        let bytes = self.read_bytes(parent_path, name)?;
        let ino = self.get_or_alloc_ino(parent_path, name);
        Some((ino, bytes.len() as u64))
    }

    fn getattr_size(&self, ino: u64) -> Option<u64> {
        // Check open writable handles first for up-to-date size
        for &(h_ino, ref buf, _) in self.open_handles.values() {
            if h_ino == ino {
                return Some(buf.len() as u64);
            }
        }
        let (parent, name) = self.ino_to_key.get(&ino)?;
        self.read_bytes(parent, name).map(|b| b.len() as u64)
    }

    fn create(&mut self, parent_path: &str, name: &str) -> (u64, u64) {
        let ino = self.get_or_alloc_ino(parent_path, name);
        self.write_bytes(parent_path, name, &[]);
        let fh = self.next_fh;
        self.next_fh += 1;
        self.open_handles.insert(fh, (ino, Vec::new(), true));
        (ino, fh)
    }

    fn open(&mut self, ino: u64, truncate: bool) -> Option<u64> {
        let (parent, name) = self.ino_to_key.get(&ino)?.clone();
        let data = if truncate {
            Vec::new()
        } else {
            self.read_bytes(&parent, &name).unwrap_or_default()
        };
        let fh = self.next_fh;
        self.next_fh += 1;
        self.open_handles.insert(fh, (ino, data, truncate));
        Some(fh)
    }

    fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Option<Vec<u8>> {
        if let Some(&(_, ref buf, _)) = self.open_handles.get(&fh) {
            let start = (offset as usize).min(buf.len());
            let end = (start + size as usize).min(buf.len());
            return Some(buf[start..end].to_vec());
        }
        let (parent, name) = self.ino_to_key.get(&ino)?;
        let buf = self.read_bytes(parent, name)?;
        let start = (offset as usize).min(buf.len());
        let end = (start + size as usize).min(buf.len());
        Some(buf[start..end].to_vec())
    }

    fn write(&mut self, fh: u64, offset: u64, data: &[u8]) -> Option<u32> {
        let (_, buf, dirty) = self.open_handles.get_mut(&fh)?;
        let end = offset as usize + data.len();
        if end > buf.len() {
            buf.resize(end, 0);
        }
        buf[offset as usize..end].copy_from_slice(data);
        *dirty = true;
        Some(data.len() as u32)
    }

    fn truncate(&mut self, ino: u64, new_size: u64) -> Option<u64> {
        for &mut (h_ino, ref mut buf, ref mut dirty) in self.open_handles.values_mut() {
            if h_ino == ino {
                buf.resize(new_size as usize, 0);
                *dirty = true;
            }
        }
        let (parent, name) = self.ino_to_key.get(&ino)?.clone();
        let mut data = self.read_bytes(&parent, &name).unwrap_or_default();
        data.resize(new_size as usize, 0);
        self.write_bytes(&parent, &name, &data);
        Some(new_size)
    }

    fn flush(&mut self, fh: u64) {
        let commit = self.open_handles.get_mut(&fh).and_then(|(ino, buf, dirty)| {
            if *dirty {
                *dirty = false;
                Some((*ino, buf.clone()))
            } else {
                None
            }
        });
        if let Some((ino, data)) = commit {
            if let Some((parent, name)) = self.ino_to_key.get(&ino).cloned() {
                self.write_bytes(&parent, &name, &data);
            }
        }
    }

    fn release(&mut self, fh: u64) {
        self.flush(fh);
        self.open_handles.remove(&fh);
    }

    fn unlink(&mut self, parent_path: &str, name: &str) {
        if name == ".directory" {
            let _ = fs::remove_file(self.storage_path_for(parent_path));
        } else {
            self.temp_files
                .remove(&(parent_path.to_string(), name.to_string()));
        }
    }

    fn rename(&mut self, old_parent: &str, old_name: &str, new_parent: &str, new_name: &str) {
        if let Some(data) = self.read_bytes(old_parent, old_name) {
            self.write_bytes(new_parent, new_name, &data);
        }
        self.unlink(old_parent, old_name);
    }
}

pub struct DufsFuseFs {
    vfs: Arc<DufsVfs>,
    views: DolphinViewStore,
    uid: u32,
    gid: u32,
}

impl DufsFuseFs {
    pub fn new(vfs: Arc<DufsVfs>) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        Self {
            vfs,
            views: DolphinViewStore::new(),
            uid,
            gid,
        }
    }

    fn to_attr(&self, meta: &NodeMeta) -> FileAttr {
        let kind = if meta.is_dir {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        let perm = if meta.is_dir { 0o755 } else { 0o644 };
        let nlink = if meta.is_dir { 2 } else { 1 };
        let blocks = (meta.size + 511) / 512;

        FileAttr {
            ino: meta.ino,
            size: meta.size,
            blocks,
            atime: meta.modified,
            mtime: meta.modified,
            ctime: meta.modified,
            crtime: meta.modified,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn view_file_attr(&self, ino: u64, size: u64) -> FileAttr {
        let now = SystemTime::now();
        FileAttr {
            ino,
            size,
            blocks: (size + 511) / 512,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn err_to_errno(err: &DufsError) -> libc::c_int {
        match err {
            DufsError::NotFound(_) => libc::ENOENT,
            DufsError::Unauthorized | DufsError::Forbidden(_) => libc::EACCES,
            DufsError::Conflict(_) => libc::EEXIST,
            DufsError::MethodNotAllowed(_) => libc::EROFS,
            DufsError::Unavailable(_) => libc::ETIMEDOUT,
            DufsError::Network(e) if e.is_timeout() || e.is_connect() => libc::ETIMEDOUT,
            DufsError::Io(e) => e.raw_os_error().unwrap_or(libc::EIO),
            _ => libc::EIO,
        }
    }
}

impl Filesystem for DufsFuseFs {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };

        if DolphinViewStore::is_view_name(name_str) {
            if let Ok(parent_meta) = self.vfs.getattr(parent) {
                if let Some((ino, size)) = self.views.lookup(&parent_meta.path, name_str) {
                    reply.entry(&KERNEL_TTL, &self.view_file_attr(ino, size), 0);
                    return;
                }
            }
            reply.error(libc::ENOENT);
            return;
        }

        match self.vfs.lookup(parent, name_str) {
            Ok(meta) => reply.entry(&KERNEL_TTL, &self.to_attr(&meta), 0),
            Err(e) => {
                debug!("lookup(parent={}, name={}) -> {}", parent, name_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        if DolphinViewStore::is_view_ino(ino) {
            match self.views.getattr_size(ino) {
                Some(size) => reply.attr(&KERNEL_TTL, &self.view_file_attr(ino, size)),
                None => reply.error(libc::ENOENT),
            }
            return;
        }
        match self.vfs.getattr(ino) {
            Ok(meta) => reply.attr(&KERNEL_TTL, &self.to_attr(&meta)),
            Err(e) => reply.error(Self::err_to_errno(&e)),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if DolphinViewStore::is_view_ino(ino) {
            let final_size = if let Some(new_size) = size {
                self.views.truncate(ino, new_size)
            } else {
                self.views.getattr_size(ino)
            };
            match final_size {
                Some(s) => reply.attr(&KERNEL_TTL, &self.view_file_attr(ino, s)),
                None => reply.error(libc::ENOENT),
            }
            return;
        }

        if let Some(new_size) = size {
            match self.vfs.truncate(ino, new_size) {
                Ok(meta) => reply.attr(&KERNEL_TTL, &self.to_attr(&meta)),
                Err(e) => {
                    error!("setattr truncate(ino={}, size={}) 失败: {}", ino, new_size, e);
                    reply.error(Self::err_to_errno(&e));
                }
            }
            return;
        }

        // Gracefully accept chmod/chown/utimens so Dolphin copy/paste doesn't warn
        match self.vfs.getattr(ino) {
            Ok(meta) => reply.attr(&KERNEL_TTL, &self.to_attr(&meta)),
            Err(e) => reply.error(Self::err_to_errno(&e)),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.vfs.readdir(ino) {
            Ok(list) => list,
            Err(e) => {
                error!("readdir(ino={}) 失败: {}", ino, e);
                reply.error(Self::err_to_errno(&e));
                return;
            }
        };

        let mut all: Vec<(u64, FileType, String)> = Vec::with_capacity(entries.len() + 2);
        all.push((ino, FileType::Directory, ".".to_string()));
        all.push((ROOT_INO, FileType::Directory, "..".to_string()));
        for item in entries {
            let ft = if item.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            all.push((item.ino, ft, item.name));
        }

        for (i, (entry_ino, ft, name)) in all.into_iter().enumerate().skip(offset as usize) {
            let next_offset = (i + 1) as i64;
            if reply.add(entry_ino, next_offset, ft, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let truncate = (flags & libc::O_TRUNC) != 0;
        if DolphinViewStore::is_view_ino(ino) {
            match self.views.open(ino, truncate) {
                Some(fh) => reply.opened(fh, 0),
                None => reply.error(libc::ENOENT),
            }
            return;
        }

        let acc_mode = flags & libc::O_ACCMODE;
        let write_mode = acc_mode == libc::O_WRONLY || acc_mode == libc::O_RDWR;

        match self.vfs.open(ino, write_mode, truncate) {
            Ok(fh) => reply.opened(fh, 0),
            Err(e) => {
                error!("open(ino={}, flags={:#x}) 失败: {}", ino, flags, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };

        if DolphinViewStore::is_view_name(name_str) {
            if let Ok(parent_meta) = self.vfs.getattr(parent) {
                let (ino, fh) = self.views.create(&parent_meta.path, name_str);
                reply.created(&KERNEL_TTL, &self.view_file_attr(ino, 0), 0, fh, 0);
                return;
            }
            reply.error(libc::ENOENT);
            return;
        }

        match self.vfs.create(parent, name_str) {
            Ok((meta, fh)) => reply.created(&KERNEL_TTL, &self.to_attr(&meta), 0, fh, 0),
            Err(e) => {
                error!("create(parent={}, name={}) 失败: {}", parent, name_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        if DolphinViewStore::is_view_ino(ino) || DolphinViewStore::is_view_fh(fh) {
            match self.views.read(ino, fh, offset as u64, size) {
                Some(data) => reply.data(&data),
                None => reply.error(libc::ENOENT),
            }
            return;
        }
        match self.vfs.read(ino, fh, offset as u64, size) {
            Ok(data) => reply.data(&data),
            Err(e) => {
                error!("read(ino={}, offset={}) 失败: {}", ino, offset, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        if DolphinViewStore::is_view_ino(ino) || DolphinViewStore::is_view_fh(fh) {
            match self.views.write(fh, offset as u64, data) {
                Some(written) => reply.written(written),
                None => reply.error(libc::EBADF),
            }
            return;
        }
        match self.vfs.write(ino, fh, offset as u64, data) {
            Ok(written) => reply.written(written),
            Err(e) => {
                error!("write(ino={}, offset={}) 失败: {}", ino, offset, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        if DolphinViewStore::is_view_ino(ino) || DolphinViewStore::is_view_fh(fh) {
            self.views.flush(fh);
            reply.ok();
            return;
        }
        match self.vfs.flush(ino, fh) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("flush(ino={}, fh={}) 失败: {}", ino, fh, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if DolphinViewStore::is_view_ino(ino) || DolphinViewStore::is_view_fh(fh) {
            self.views.release(fh);
            reply.ok();
            return;
        }
        match self.vfs.release(ino, fh) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(Self::err_to_errno(&e)),
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        match self.vfs.mkdir(parent, name_str) {
            Ok(meta) => reply.entry(&KERNEL_TTL, &self.to_attr(&meta), 0),
            Err(e) => {
                error!("mkdir(parent={}, name={}) 失败: {}", parent, name_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        if DolphinViewStore::is_view_name(name_str) {
            if let Ok(parent_meta) = self.vfs.getattr(parent) {
                self.views.unlink(&parent_meta.path, name_str);
            }
            reply.ok();
            return;
        }
        match self.vfs.unlink(parent, name_str) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("unlink(parent={}, name={}) 失败: {}", parent, name_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::EINVAL);
            return;
        };
        match self.vfs.rmdir(parent, name_str) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("rmdir(parent={}, name={}) 失败: {}", parent, name_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let (Some(old_str), Some(new_str)) = (name.to_str(), newname.to_str()) else {
            reply.error(libc::EINVAL);
            return;
        };
        if DolphinViewStore::is_view_name(old_str) || DolphinViewStore::is_view_name(new_str) {
            if let (Ok(old_p), Ok(new_p)) = (self.vfs.getattr(parent), self.vfs.getattr(newparent)) {
                self.views.rename(&old_p.path, old_str, &new_p.path, new_str);
            }
            reply.ok();
            return;
        }
        match self.vfs.rename(parent, old_str, newparent, new_str) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!("rename({} -> {}) 失败: {}", old_str, new_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        // Report 100 GiB virtual free space so Dolphin/file managers allow drag-and-drop
        let bsize: u32 = 4096;
        let total_blocks: u64 = (100 * 1024 * 1024 * 1024) / bsize as u64;
        reply.statfs(total_blocks, total_blocks, total_blocks, 1_000_000, 1_000_000, bsize, 255, bsize);
    }
}

/// If a previous crash left a stale FUSE mountpoint (ENOTCONN), lazy-unmount it cleanly.
fn cleanup_stale_mount(mount_point: &Path) {
    if let Err(e) = fs::metadata(mount_point) {
        if e.raw_os_error() == Some(libc::ENOTCONN) {
            info!("检测到残留 FUSE 挂载点 {:?}，正在自动清理", mount_point);
            lazy_unmount(mount_point);
        }
    }
}

/// Non-blocking lazy unmount so Dolphin / open terminals never hang during disconnect or exit.
fn lazy_unmount(mount_point: &Path) {
    let ok = std::process::Command::new("fusermount3")
        .args(["-uz"])
        .arg(mount_point)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        let _ = std::process::Command::new("fusermount")
            .args(["-uz"])
            .arg(mount_point)
            .status();
    }
}

pub struct MountHandle {
    session: Option<BackgroundSession>,
    vfs: Arc<DufsVfs>,
    mount_point: std::path::PathBuf,
}

impl MountHandle {
    pub fn mount(vfs: Arc<DufsVfs>, mount_point: &Path) -> anyhow::Result<Self> {
        cleanup_stale_mount(mount_point);
        fs::create_dir_all(mount_point)?;
        let fs = DufsFuseFs::new(vfs.clone());
        let options = vec![
            MountOption::FSName("local-drive".to_string()),
            // Use "davfs" subtype so KDE/Dolphin recognizes this mount as a remote
            // WebDAV filesystem and avoids aggressive thumbnail/recursive scanning.
            MountOption::Subtype("davfs".to_string()),
            MountOption::DefaultPermissions,
        ];
        info!("正在挂载 FUSE3 到 {:?}", mount_point);
        let session = fuser::spawn_mount2(fs, mount_point, &options)?;
        Ok(Self {
            session: Some(session),
            vfs,
            mount_point: mount_point.to_path_buf(),
        })
    }

    pub fn vfs(&self) -> &Arc<DufsVfs> {
        &self.vfs
    }

    pub fn mount_point(&self) -> &Path {
        &self.mount_point
    }

    pub fn set_label(&self, _label: &str) {}

    pub fn unmount(mut self) {
        if self.mounted() {
            if let Some(session) = self.session.take() {
                info!("正在安全卸载 {:?}", self.mount_point);
                lazy_unmount(&self.mount_point);
                drop(session);
                let _ = fs::remove_dir(&self.mount_point);
            }
        }
    }

    fn mounted(&self) -> bool {
        self.session.is_some()
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            info!("自动卸载 {:?}", self.mount_point);
            lazy_unmount(&self.mount_point);
            drop(session);
            let _ = fs::remove_dir(&self.mount_point);
        }
    }
}
