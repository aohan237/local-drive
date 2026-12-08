use crate::vfs::{DufsVfs, NodeMeta, ROOT_INO};
use async_trait::async_trait;
use dufs_core::DufsError;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, specdata3,
};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tempfile::NamedTempFile;
use tracing::{debug, error, info};

/// Synthetic inode base for macOS Finder ephemeral metadata files (`._*`, `.DS_Store`).
/// They succeed in RAM so Finder never aborts drag-and-drop, while NEVER polluting remote `dufs`.
const EPHEMERAL_INO_BASE: u64 = 1 << 60;
const IDLE_FLUSH_DELAY: Duration = Duration::from_millis(1500);

struct PendingWrite {
    remote_path: String,
    temp_file: NamedTempFile,
    size: u64,
    dirty: bool,
    uploading: bool,
    generation: u64,
    last_write: Instant,
}

struct EphemeralFile {
    ino: u64,
    data: Vec<u8>,
    modified: SystemTime,
}

struct EphemeralStore {
    next_ino: AtomicU64,
    key_to_ino: HashMap<(u64, String), u64>,
    files: HashMap<u64, EphemeralFile>,
}

impl EphemeralStore {
    fn new() -> Self {
        Self {
            next_ino: AtomicU64::new(EPHEMERAL_INO_BASE),
            key_to_ino: HashMap::new(),
            files: HashMap::new(),
        }
    }

    fn is_ephemeral_name(name: &str) -> bool {
        name == ".DS_Store" || name.starts_with("._")
    }

    fn is_ephemeral_ino(ino: u64) -> bool {
        ino >= EPHEMERAL_INO_BASE
    }

    fn get_or_create(&mut self, dirid: u64, name: &str) -> u64 {
        let key = (dirid, name.to_string());
        if let Some(&ino) = self.key_to_ino.get(&key) {
            return ino;
        }
        let ino = self.next_ino.fetch_add(1, Ordering::Relaxed);
        self.key_to_ino.insert(key, ino);
        self.files.insert(
            ino,
            EphemeralFile {
                ino,
                data: Vec::new(),
                modified: SystemTime::now(),
            },
        );
        ino
    }
}

struct DufsNfsFs {
    vfs: Arc<DufsVfs>,
    pending: Arc<Mutex<HashMap<fileid3, PendingWrite>>>,
    ephemeral: Mutex<EphemeralStore>,
    uid: u32,
    gid: u32,
}

impl DufsNfsFs {
    fn new(vfs: Arc<DufsVfs>, pending: Arc<Mutex<HashMap<fileid3, PendingWrite>>>) -> Self {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        Self {
            vfs,
            pending,
            ephemeral: Mutex::new(EphemeralStore::new()),
            uid,
            gid,
        }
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

    fn ephemeral_fattr(&self, f: &EphemeralFile) -> fattr3 {
        let dur = f
            .modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let ts = nfstime3 {
            seconds: dur.as_secs().min(u32::MAX as u64) as u32,
            nseconds: dur.subsec_nanos(),
        };
        fattr3 {
            ftype: ftype3::NF3REG,
            mode: 0o644,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            size: f.data.len() as u64,
            used: f.data.len() as u64,
            rdev: specdata3::default(),
            fsid: 1,
            fileid: f.ino,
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

/// Atomically snapshot and upload a pending write buffer to remote `dufs` via streaming HTTP PUT.
/// Prevents any race between concurrent NFS WRITE RPCs and in-flight HTTP uploads.
fn flush_pending_id(
    vfs: &DufsVfs,
    pending: &Mutex<HashMap<fileid3, PendingWrite>>,
    id: fileid3,
) -> Result<(), DufsError> {
    loop {
        let snap_info = {
            let mut map = pending.lock().unwrap();
            let Some(pw) = map.get_mut(&id) else {
                return Ok(());
            };
            if !pw.dirty || pw.uploading {
                return Ok(());
            }
            pw.temp_file.as_file_mut().flush()?;
            let snapshot = NamedTempFile::new()?;
            fs::copy(pw.temp_file.path(), snapshot.path())?;
            pw.uploading = true;
            pw.dirty = false;
            (pw.remote_path.clone(), snapshot, pw.generation)
        };

        let (remote_path, snapshot, uploaded_gen) = snap_info;
        let client = vfs.client();
        let upload_res = client.upload_file(&remote_path, snapshot.path());

        let need_retry = {
            let mut map = pending.lock().unwrap();
            if let Some(pw) = map.get_mut(&id) {
                pw.uploading = false;
                if upload_res.is_err() {
                    pw.dirty = true;
                    false
                } else if pw.generation != uploaded_gen {
                    // More WRITE chunks arrived while uploading; loop once more to upload final state
                    pw.dirty = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };

        upload_res?;
        vfs.invalidate_parent_dir(&remote_path);
        debug!("macOS NFS 原子快照上传完成: {}", remote_path);
        if !need_retry {
            return Ok(());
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
        if EphemeralStore::is_ephemeral_name(name) {
            let eph = self.ephemeral.lock().unwrap();
            return eph
                .key_to_ino
                .get(&(dirid, name.to_string()))
                .copied()
                .ok_or(nfsstat3::NFS3ERR_NOENT);
        }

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
        if EphemeralStore::is_ephemeral_ino(id) {
            let eph = self.ephemeral.lock().unwrap();
            let f = eph.files.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            return Ok(self.ephemeral_fattr(f));
        }
        let meta = self.vfs.getattr(id).map_err(|e| Self::map_err(&e))?;
        Ok(self.to_fattr(&meta))
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if EphemeralStore::is_ephemeral_ino(id) {
            let mut eph = self.ephemeral.lock().unwrap();
            let f = eph.files.get_mut(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if let nfsserve::nfs::set_size3::size(new_size) = setattr.size {
                f.data.resize(new_size as usize, 0);
            }
            f.modified = SystemTime::now();
            return Ok(self.ephemeral_fattr(f));
        }

        if let nfsserve::nfs::set_size3::size(new_size) = setattr.size {
            let mut handled = false;
            {
                let mut map = self.pending.lock().unwrap();
                if let Some(pw) = map.get_mut(&id) {
                    pw.temp_file
                        .as_file_mut()
                        .set_len(new_size)
                        .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                    pw.size = new_size;
                    pw.dirty = true;
                    pw.generation = pw.generation.wrapping_add(1);
                    pw.last_write = Instant::now();
                    handled = true;
                }
            }
            if handled {
                let meta = self
                    .vfs
                    .update_node_size(id, new_size)
                    .map_err(|e| Self::map_err(&e))?;
                return Ok(self.to_fattr(&meta));
            }
            let vfs = self.vfs.clone();
            let meta = tokio::task::spawn_blocking(move || vfs.truncate(id, new_size))
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .map_err(|e| Self::map_err(&e))?;
            return Ok(self.to_fattr(&meta));
        }

        // Finder calls setattr (mtime/mode) right after finishing all WRITE chunks — flush now!
        let has_dirty = self
            .pending
            .lock()
            .unwrap()
            .get(&id)
            .map(|p| p.dirty)
            .unwrap_or(false);
        if has_dirty {
            let vfs = self.vfs.clone();
            let pending = self.pending.clone();
            tokio::task::spawn_blocking(move || flush_pending_id(&vfs, &pending, id))
                .await
                .map_err(|_| nfsstat3::NFS3ERR_IO)?
                .map_err(|e| Self::map_err(&e))?;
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
        if EphemeralStore::is_ephemeral_ino(id) {
            let eph = self.ephemeral.lock().unwrap();
            let f = eph.files.get(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let start = (offset as usize).min(f.data.len());
            let end = (start + count as usize).min(f.data.len());
            let eof = end >= f.data.len();
            return Ok((f.data[start..end].to_vec(), eof));
        }

        // If the file is currently buffered locally, read from its temp file
        {
            let mut map = self.pending.lock().unwrap();
            if let Some(pw) = map.get_mut(&id) {
                let f = pw.temp_file.as_file_mut();
                f.seek(SeekFrom::Start(offset))
                    .map_err(|_| nfsstat3::NFS3ERR_IO)?;
                let mut buf = vec![0u8; count as usize];
                let n = f.read(&mut buf).map_err(|_| nfsstat3::NFS3ERR_IO)?;
                buf.truncate(n);
                let eof = offset + (n as u64) >= pw.size || n == 0;
                return Ok((buf, eof));
            }
        }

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
        if EphemeralStore::is_ephemeral_ino(id) {
            let mut eph = self.ephemeral.lock().unwrap();
            let f = eph.files.get_mut(&id).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            let end = offset as usize + data.len();
            if end > f.data.len() {
                f.data.resize(end, 0);
            }
            f.data[offset as usize..end].copy_from_slice(data);
            f.modified = SystemTime::now();
            return Ok(self.ephemeral_fattr(f));
        }

        // Ensure a local PendingWrite buffer exists (download existing file once if editing an existing file)
        let needs_init = !self.pending.lock().unwrap().contains_key(&id);
        if needs_init {
            let vfs = self.vfs.clone();
            let pending = self.pending.clone();
            tokio::task::spawn_blocking(move || {
                let meta = vfs.getattr(id)?;
                let mut temp = NamedTempFile::new()?;
                if meta.size > 0 {
                    if let Err(e) = vfs.client().download_to_writer(&meta.path, temp.as_file_mut()) {
                        if !matches!(e, DufsError::NotFound(_)) {
                            return Err(e);
                        }
                    }
                    temp.as_file_mut().flush()?;
                }
                let mut map = pending.lock().unwrap();
                map.entry(id).or_insert(PendingWrite {
                    remote_path: meta.path,
                    temp_file: temp,
                    size: meta.size,
                    dirty: false,
                    uploading: false,
                    generation: 0,
                    last_write: Instant::now(),
                });
                Ok::<_, DufsError>(())
            })
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?
            .map_err(|e| Self::map_err(&e))?;
        }

        // Coalesced local write (<0.1ms per chunk — never blocks NFSv3!)
        let new_size = {
            let mut map = self.pending.lock().unwrap();
            let pw = map.get_mut(&id).ok_or(nfsstat3::NFS3ERR_IO)?;
            let f = pw.temp_file.as_file_mut();
            f.seek(SeekFrom::Start(offset))
                .map_err(|_| nfsstat3::NFS3ERR_IO)?;
            f.write_all(data).map_err(|_| nfsstat3::NFS3ERR_IO)?;
            let end = offset + data.len() as u64;
            if end > pw.size {
                pw.size = end;
            }
            pw.dirty = true;
            pw.generation = pw.generation.wrapping_add(1);
            pw.last_write = Instant::now();
            pw.size
        };

        let meta = self
            .vfs
            .update_node_size(id, new_size)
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

        if EphemeralStore::is_ephemeral_name(&name) {
            let mut eph = self.ephemeral.lock().unwrap();
            let ino = eph.get_or_create(dirid, &name);
            let f = eph.files.get(&ino).unwrap();
            return Ok((ino, self.ephemeral_fattr(f)));
        }

        let meta = self
            .vfs
            .alloc_pending_file(dirid, &name)
            .map_err(|e| Self::map_err(&e))?;
        let temp = NamedTempFile::new().map_err(|_| nfsstat3::NFS3ERR_IO)?;
        {
            let mut map = self.pending.lock().unwrap();
            map.insert(
                meta.ino,
                PendingWrite {
                    remote_path: meta.path.clone(),
                    temp_file: temp,
                    size: 0,
                    dirty: true,
                    uploading: false,
                    generation: 1,
                    last_write: Instant::now(),
                },
            );
        }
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
        if EphemeralStore::is_ephemeral_name(&name) {
            let mut eph = self.ephemeral.lock().unwrap();
            if let Some(ino) = eph.key_to_ino.remove(&(dirid, name)) {
                eph.files.remove(&ino);
            }
            return Ok(());
        }

        // Drop any pending write buffer for this file if present
        if let Ok(meta) = self.vfs.lookup(dirid, &name) {
            self.pending.lock().unwrap().remove(&meta.ino);
        }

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

        if EphemeralStore::is_ephemeral_name(&from) || EphemeralStore::is_ephemeral_name(&to) {
            return Ok(());
        }

        // Flush source file before renaming if it has pending writes
        if let Ok(meta) = self.vfs.lookup(from_dirid, &from) {
            let vfs = self.vfs.clone();
            let pending = self.pending.clone();
            let ino = meta.ino;
            let _ = tokio::task::spawn_blocking(move || flush_pending_id(&vfs, &pending, ino)).await;
            self.pending.lock().unwrap().remove(&ino);
        }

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
        let pending = Arc::new(Mutex::new(HashMap::<fileid3, PendingWrite>::new()));

        // Background idle flusher: uploads any pending writes after 600ms of inactivity
        {
            let vfs_flusher = vfs.clone();
            let pending_flusher = pending.clone();
            let stop_flusher = stop.clone();
            std::thread::spawn(move || {
                while !stop_flusher.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(300));
                    let due_ids: Vec<fileid3> = {
                        let map = pending_flusher.lock().unwrap();
                        map.iter()
                            .filter(|(_, pw)| pw.dirty && pw.last_write.elapsed() >= IDLE_FLUSH_DELAY)
                            .map(|(&id, _)| id)
                            .collect()
                    };
                    for id in due_ids {
                        if let Err(e) = flush_pending_id(&vfs_flusher, &pending_flusher, id) {
                            error!("macOS 后台延迟上传失败 (ino={}): {}", id, e);
                        }
                    }
                    // Evict clean, non-uploading buffers idle for > 30s to keep disk/RAM lightweight
                    let mut map = pending_flusher.lock().unwrap();
                    map.retain(|_, pw| {
                        pw.dirty || pw.uploading || pw.last_write.elapsed() < Duration::from_secs(30)
                    });
                }
            });
        }

        let (port_tx, port_rx) = std::sync::mpsc::channel::<anyhow::Result<u16>>();
        let vfs_server = vfs.clone();
        let pending_server = pending.clone();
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
                let nfs_fs = DufsNfsFs::new(vfs_server, pending_server);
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
