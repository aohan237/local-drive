use crate::vfs::{DufsVfs, NodeMeta, ROOT_INO};
use async_trait::async_trait;
use dufs_core::DufsError;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, specdata3,
};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{debug, error, info};

struct DufsNfsFs {
    vfs: Arc<DufsVfs>,
    uid: u32,
    gid: u32,
}

impl DufsNfsFs {
    fn new(vfs: Arc<DufsVfs>) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        Self { vfs, uid, gid }
    }

    fn to_fattr(&self, meta: &NodeMeta) -> fattr3 {
        let (ftype, mode, nlink) = if meta.is_dir {
            (ftype3::NF3DIR, 0o755, 2)
        } else {
            (ftype3::NF3REG, 0o644, 1)
        };
        let dur = meta
            .modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let ts = nfstime3 {
            seconds: dur.as_secs().min(u32::MAX as u64) as u32,
            nseconds: dur.subsec_nanos(),
        };
        fattr3 {
            ftype,
            mode,
            nlink,
            uid: self.uid,
            gid: self.gid,
            size: meta.size,
            used: meta.size,
            rdev: specdata3::default(),
            fsid: 1,
            fileid: meta.ino,
            atime: ts,
            mtime: ts,
            ctime: ts,
        }
    }

    fn map_err(e: &DufsError) -> nfsstat3 {
        match e {
            DufsError::NotFound(_) => nfsstat3::NFS3ERR_NOENT,
            DufsError::Unauthorized | DufsError::Forbidden(_) => nfsstat3::NFS3ERR_ACCES,
            DufsError::Conflict(_) => nfsstat3::NFS3ERR_EXIST,
            DufsError::MethodNotAllowed(_) => nfsstat3::NFS3ERR_ROFS,
            _ => nfsstat3::NFS3ERR_IO,
        }
    }
}

#[async_trait]
impl NFSFileSystem for DufsNfsFs {
    fn root_dir(&self) -> fileid3 {
        ROOT_INO
    }

    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = std::str::from_utf8(filename).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        let vfs = self.vfs.clone();
        let name_owned = name.to_string();
        let res = tokio::task::spawn_blocking(move || vfs.lookup(dirid, &name_owned))
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        match res {
            Ok(meta) => Ok(meta.ino),
            Err(e) => {
                debug!("nfs lookup({}, {}) -> {}", dirid, name, e);
                Err(Self::map_err(&e))
            }
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let meta = self.vfs.getattr(id).map_err(|e| Self::map_err(&e))?;
        Ok(self.to_fattr(&meta))
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if let nfsserve::nfs::set_size3::size(new_size) = setattr.size {
            let vfs = self.vfs.clone();
            let meta = tokio::task::spawn_blocking(move || vfs.truncate(id, new_size))
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .map_err(|e| Self::map_err(&e))?;
            return Ok(self.to_fattr(&meta));
        }
        let meta = self.vfs.getattr(id).map_err(|e| Self::map_err(&e))?;
        Ok(self.to_fattr(&meta))
    }

    async fn read(
        &self,
        id: fileid3,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        let vfs = self.vfs.clone();
        let (data, eof) = tokio::task::spawn_blocking(move || {
            let meta = vfs.getattr(id)?;
            if offset >= meta.size {
                return Ok::<_, DufsError>((Vec::new(), true));
            }
            let data = vfs.client().read_range(&meta.path, offset, count as u64)?;
            let eof = offset + (data.len() as u64) >= meta.size || data.is_empty();
            Ok((data, eof))
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_IO)?
        .map_err(|e| Self::map_err(&e))?;
        Ok((data, eof))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let vfs = self.vfs.clone();
        let bytes = data.to_vec();
        let meta = tokio::task::spawn_blocking(move || {
            let fh = vfs.open(id, true, false)?;
            let _ = vfs.write(id, fh, offset, &bytes)?;
            vfs.release(id, fh)?;
            vfs.getattr(id)
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_IO)?
        .map_err(|e| Self::map_err(&e))?;
        Ok(self.to_fattr(&meta))
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        _attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = std::str::from_utf8(filename)
            .map_err(|_| nfsstat3::NFS3ERR_INVAL)?
            .to_string();
        let vfs = self.vfs.clone();
        let meta = tokio::task::spawn_blocking(move || {
            let (meta, fh) = vfs.create(dirid, &name)?;
            vfs.release(meta.ino, fh)?;
            Ok::<_, DufsError>(meta)
        })
        .await
        .map_err(|_| nfsstat3::NFS3ERR_IO)?
        .map_err(|e| Self::map_err(&e))?;
        Ok((meta.ino, self.to_fattr(&meta)))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        let (id, _) = self.create(dirid, filename, sattr3::default()).await?;
        Ok(id)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = std::str::from_utf8(dirname)
            .map_err(|_| nfsstat3::NFS3ERR_INVAL)?
            .to_string();
        let vfs = self.vfs.clone();
        let meta = tokio::task::spawn_blocking(move || vfs.mkdir(dirid, &name))
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .map_err(|e| Self::map_err(&e))?;
        Ok((meta.ino, self.to_fattr(&meta)))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = std::str::from_utf8(filename)
            .map_err(|_| nfsstat3::NFS3ERR_INVAL)?
            .to_string();
        let vfs = self.vfs.clone();
        tokio::task::spawn_blocking(move || vfs.unlink(dirid, &name))
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .map_err(|e| Self::map_err(&e))
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        let from = std::str::from_utf8(from_filename)
            .map_err(|_| nfsstat3::NFS3ERR_INVAL)?
            .to_string();
        let to = std::str::from_utf8(to_filename)
            .map_err(|_| nfsstat3::NFS3ERR_INVAL)?
            .to_string();
        let vfs = self.vfs.clone();
        tokio::task::spawn_blocking(move || vfs.rename(from_dirid, &from, to_dirid, &to))
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .map_err(|e| Self::map_err(&e))
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let vfs = self.vfs.clone();
        let items = tokio::task::spawn_blocking(move || vfs.readdir(dirid))
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .map_err(|e| Self::map_err(&e))?;

        let mut start_idx = 0;
        if start_after > 0 {
            if let Some(pos) = items.iter().position(|e| e.ino == start_after) {
                start_idx = pos + 1;
            } else {
                return Ok(ReadDirResult {
                    entries: Vec::new(),
                    end: true,
                });
            }
        }

        let mut entries = Vec::new();
        let mut end = true;
        for item in items.iter().skip(start_idx) {
            if entries.len() >= max_entries {
                end = false;
                break;
            }
            if let Ok(meta) = self.vfs.getattr(item.ino) {
                entries.push(DirEntry {
                    fileid: item.ino,
                    name: item.name.as_bytes().into(),
                    attr: self.to_fattr(&meta),
                });
            }
        }
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

fn force_unmount_macos(mount_point: &Path) {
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

pub struct MountHandle {
    vfs: Arc<DufsVfs>,
    mount_point: PathBuf,
    stop: Arc<AtomicBool>,
    mounted: bool,
}

impl MountHandle {
    pub fn mount(vfs: Arc<DufsVfs>, mount_point: &Path) -> anyhow::Result<Self> {
        force_unmount_macos(mount_point);
        fs::create_dir_all(mount_point)?;

        let stop = Arc::new(AtomicBool::new(false));
        let (port_tx, port_rx) = std::sync::mpsc::channel::<anyhow::Result<u16>>();
        let vfs_server = vfs.clone();
        let stop_server = stop.clone();

        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = port_tx.send(Err(e.into()));
                    return;
                }
            };

            rt.block_on(async move {
                let nfs_fs = DufsNfsFs::new(vfs_server);
                let listener = match NFSTcpListener::bind("127.0.0.1:0", nfs_fs).await {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = port_tx.send(Err(anyhow::anyhow!("NFSv3 监听启动失败: {}", e)));
                        return;
                    }
                };
                let port = listener.get_listen_port();
                let _ = port_tx.send(Ok(port));
                info!("macOS 本地 NFSv3 回环服务已启动: 127.0.0.1:{}", port);

                tokio::select! {
                    res = listener.handle_forever() => {
                        if let Err(e) = res {
                            error!("NFSv3 服务退出: {}", e);
                        }
                    }
                    _ = async {
                        while !stop_server.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    } => {}
                }
            });
        });

        let port = port_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| anyhow::anyhow!("启动本地 NFSv3 服务超时"))??;

        // `nobrowse` hides the ugly `127.0.0.1` network server entry from Finder's sidebar,
        // while the mount folder itself (`~/<label>`) is directly accessible and opens cleanly in Finder.
        // `soft,timeo=20,retrans=2,noresvport` guarantees non-root mount and Finder never freezes.
        let opts = format!(
            "nolocks,vers=3,tcp,noresvport,nobrowse,rsize=131072,wsize=131072,soft,timeo=20,retrans=2,port={0},mountport={0}",
            port
        );
        let output = Command::new("mount_nfs")
            .args(["-o", &opts, "127.0.0.1:/"])
            .arg(mount_point)
            .output()?;

        if !output.status.success() {
            stop.store(true, Ordering::Relaxed);
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!(
                "mount_nfs 挂载失败（退出码 {:?}）: {}",
                output.status.code(),
                stderr.trim()
            );
        }

        info!("macOS NFSv3 挂载成功: {:?}", mount_point);
        Ok(Self {
            vfs,
            mount_point: mount_point.to_path_buf(),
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

    pub fn set_label(&self, _label: &str) {}

    pub fn unmount(mut self) {
        if self.mounted {
            self.mounted = false;
            force_unmount_macos(&self.mount_point);
            let _ = fs::remove_dir(&self.mount_point);
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for MountHandle {
    fn drop(&mut self) {
        if self.mounted {
            self.mounted = false;
            force_unmount_macos(&self.mount_point);
            let _ = fs::remove_dir(&self.mount_point);
            self.stop.store(true, Ordering::Relaxed);
        }
    }
}
