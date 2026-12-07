use crate::vfs::{DufsVfs, NodeMeta, ROOT_INO};
use dufs_core::DufsError;
use fuser::{
    BackgroundSession, FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    TimeOrNow,
};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{debug, error, info};

const KERNEL_TTL: Duration = Duration::from_secs(1);

pub struct DufsFuseFs {
    vfs: Arc<DufsVfs>,
    uid: u32,
    gid: u32,
}

impl DufsFuseFs {
    pub fn new(vfs: Arc<DufsVfs>) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        Self { vfs, uid, gid }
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
        match self.vfs.lookup(parent, name_str) {
            Ok(meta) => reply.entry(&KERNEL_TTL, &self.to_attr(&meta), 0),
            Err(e) => {
                debug!("lookup(parent={}, name={}) -> {}", parent, name_str, e);
                reply.error(Self::err_to_errno(&e));
            }
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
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
        let acc_mode = flags & libc::O_ACCMODE;
        let write_mode = acc_mode == libc::O_WRONLY || acc_mode == libc::O_RDWR;
        let truncate = (flags & libc::O_TRUNC) != 0;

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
        match self.vfs.rename(parent, old_str, newparent, new_str) {
            Ok(()) => reply.ok(),
            Err(e) => {
                error!(
                    "rename({} -> {}) 失败: {}",
                    old_str, new_str, e
                );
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

pub struct MountHandle {
    session: Option<BackgroundSession>,
    vfs: Arc<DufsVfs>,
    mount_point: std::path::PathBuf,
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
        if let Some(session) = self.session.take() {
            info!("正在安全卸载 {:?}", self.mount_point);
            lazy_unmount(&self.mount_point);
            drop(session);
        }
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            info!("自动卸载 {:?}", self.mount_point);
            lazy_unmount(&self.mount_point);
            drop(session);
        }
    }
}
