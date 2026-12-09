use dufs_core::{DufsClient, DufsError, RemoteEntry};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tempfile::NamedTempFile;
use tracing::{debug, error, info};

pub const ROOT_INO: u64 = 1;
const DIR_CACHE_TTL: Duration = Duration::from_secs(3);
const READ_AHEAD_SIZE: u64 = 256 * 1024; // 256 KiB read-ahead buffer

#[derive(Debug, Clone)]
pub struct NodeMeta {
    pub ino: u64,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Debug, Clone)]
pub struct DirEntryItem {
    pub ino: u64,
    pub name: String,
    pub is_dir: bool,
}

struct CachedDir {
    entries: Vec<DirEntryItem>,
    fetched_at: Instant,
}

struct ReadCache {
    offset: u64,
    data: Vec<u8>,
}

enum HandleKind {
    ReadOnly {
        read_cache: Option<ReadCache>,
    },
    Writable {
        temp_file: NamedTempFile,
        dirty: bool,
    },
}

struct OpenHandle {
    ino: u64,
    kind: HandleKind,
}

struct VfsState {
    next_ino: u64,
    next_fh: u64,
    ino_to_node: HashMap<u64, NodeMeta>,
    path_to_ino: HashMap<String, u64>,
    dir_cache: HashMap<u64, CachedDir>,
}

impl VfsState {
    fn new() -> Self {
        let mut ino_to_node = HashMap::new();
        let mut path_to_ino = HashMap::new();
        ino_to_node.insert(
            ROOT_INO,
            NodeMeta {
                ino: ROOT_INO,
                path: "/".to_string(),
                is_dir: true,
                size: 0,
                modified: SystemTime::now(),
            },
        );
        path_to_ino.insert("/".to_string(), ROOT_INO);

        Self {
            next_ino: ROOT_INO + 1,
            next_fh: 1,
            ino_to_node,
            path_to_ino,
            dir_cache: HashMap::new(),
        }
    }

    fn upsert_entry(&mut self, entry: &RemoteEntry) -> u64 {
        if let Some(&ino) = self.path_to_ino.get(&entry.path) {
            if let Some(node) = self.ino_to_node.get_mut(&ino) {
                node.is_dir = entry.is_dir;
                node.size = entry.size;
                node.modified = entry.modified;
            }
            ino
        } else {
            let ino = self.next_ino;
            self.next_ino += 1;
            self.path_to_ino.insert(entry.path.clone(), ino);
            self.ino_to_node.insert(
                ino,
                NodeMeta {
                    ino,
                    path: entry.path.clone(),
                    is_dir: entry.is_dir,
                    size: entry.size,
                    modified: entry.modified,
                },
            );
            ino
        }
    }

    fn alloc_local_node(&mut self, path: String, is_dir: bool) -> NodeMeta {
        let ino = if let Some(&existing) = self.path_to_ino.get(&path) {
            existing
        } else {
            let id = self.next_ino;
            self.next_ino += 1;
            id
        };
        let meta = NodeMeta {
            ino,
            path: path.clone(),
            is_dir,
            size: 0,
            modified: SystemTime::now(),
        };
        self.path_to_ino.insert(path, ino);
        self.ino_to_node.insert(ino, meta.clone());
        meta
    }

    fn remove_path(&mut self, path: &str) {
        if let Some(ino) = self.path_to_ino.remove(path) {
            self.ino_to_node.remove(&ino);
            self.dir_cache.remove(&ino);
        }
        // Also clean up any descendants if it was a directory
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let to_remove: Vec<String> = self
            .path_to_ino
            .keys()
            .filter(|p| p.starts_with(&prefix))
            .cloned()
            .collect();
        for p in to_remove {
            if let Some(ino) = self.path_to_ino.remove(&p) {
                self.ino_to_node.remove(&ino);
                self.dir_cache.remove(&ino);
            }
        }
    }

    fn rename_path(&mut self, old_path: &str, new_path: &str) {
        // Remove any existing target at new_path
        if new_path != old_path {
            self.remove_path(new_path);
        }

        if let Some(ino) = self.path_to_ino.remove(old_path) {
            self.path_to_ino.insert(new_path.to_string(), ino);
            if let Some(node) = self.ino_to_node.get_mut(&ino) {
                node.path = new_path.to_string();
                node.modified = SystemTime::now();
            }
        }

        let old_prefix = format!("{}/", old_path.trim_end_matches('/'));
        let new_prefix = format!("{}/", new_path.trim_end_matches('/'));
        let descendants: Vec<(String, u64)> = self
            .path_to_ino
            .iter()
            .filter(|(p, _)| p.starts_with(&old_prefix))
            .map(|(p, &ino)| (p.clone(), ino))
            .collect();

        for (old_desc, ino) in descendants {
            self.path_to_ino.remove(&old_desc);
            let suffix = &old_desc[old_prefix.len()..];
            let new_desc = format!("{}{}", new_prefix, suffix);
            self.path_to_ino.insert(new_desc.clone(), ino);
            if let Some(node) = self.ino_to_node.get_mut(&ino) {
                node.path = new_desc;
            }
        }
    }

    fn reset_for_account_switch(&mut self) {
        self.ino_to_node.retain(|&ino, _| ino == ROOT_INO);
        self.path_to_ino.retain(|p, _| p == "/");
        self.dir_cache.clear();
        if let Some(root) = self.ino_to_node.get_mut(&ROOT_INO) {
            root.modified = SystemTime::now();
        }
    }
}

pub struct DufsVfs {
    client: RwLock<Arc<DufsClient>>,
    state: Mutex<VfsState>,
    handles: Mutex<HashMap<u64, OpenHandle>>,
}

impl DufsVfs {
    pub fn new(client: DufsClient) -> Self {
        Self {
            client: RwLock::new(Arc::new(client)),
            state: Mutex::new(VfsState::new()),
            handles: Mutex::new(HashMap::new()),
        }
    }

    pub fn client(&self) -> Arc<DufsClient> {
        self.client.read().unwrap().clone()
    }

    /// Hot-swap the active DufsClient (for live account switching without unmounting).
    pub fn switch_client(&self, new_client: DufsClient) {
        {
            let mut guard = self.client.write().unwrap();
            *guard = Arc::new(new_client);
        }
        {
            let mut state = self.state.lock().unwrap();
            state.reset_for_account_switch();
        }
        {
            let mut handles = self.handles.lock().unwrap();
            handles.clear();
        }
        info!("VFS 已热切换账号并清理缓存");
    }

    /// Force-invalidate cached directory listings and reset network circuit breaker.
    pub fn invalidate_cache(&self) {
        self.client().reset_circuit();
        let mut state = self.state.lock().unwrap();
        state.dir_cache.clear();
        debug!("VFS 目录缓存与熔断状态已重置");
    }

    /// Invalidate cache, actively fetch the root directory, and return the entry count
    /// so callers can verify the refresh actually succeeded.
    pub fn refresh_and_verify(&self) -> Result<usize, DufsError> {
        self.invalidate_cache();
        let entries = self.readdir(ROOT_INO)?;
        Ok(entries.len())
    }

    pub fn getattr(&self, ino: u64) -> Result<NodeMeta, DufsError> {
        let state = self.state.lock().unwrap();
        state
            .ino_to_node
            .get(&ino)
            .cloned()
            .ok_or_else(|| DufsError::NotFound(format!("ino={}", ino)))
    }

    pub fn lookup(&self, parent_ino: u64, name: &str) -> Result<NodeMeta, DufsError> {
        let parent_path = {
            let state = self.state.lock().unwrap();
            state
                .ino_to_node
                .get(&parent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("parent ino={}", parent_ino)))?
        };

        let child_path = join_remote_path(&parent_path, name);
        if is_trash_path(&child_path) {
            return Err(DufsError::NotFound(child_path));
        }

        // Fast path: if parent dir cache is fresh and entry exists in inode table, return it.
        {
            let state = self.state.lock().unwrap();
            let cache_fresh = state
                .dir_cache
                .get(&parent_ino)
                .map(|c| c.fetched_at.elapsed() < DIR_CACHE_TTL)
                .unwrap_or(false);

            if let Some(&child_ino) = state.path_to_ino.get(&child_path) {
                if cache_fresh {
                    if let Some(meta) = state.ino_to_node.get(&child_ino) {
                        return Ok(meta.clone());
                    }
                }
            } else if cache_fresh {
                return Err(DufsError::NotFound(child_path));
            }
        }

        // Slow path: stat on server
        let client = self.client();
        let entry = client.stat(&child_path)?;
        let mut state = self.state.lock().unwrap();
        let ino = state.upsert_entry(&entry);
        Ok(state.ino_to_node.get(&ino).unwrap().clone())
    }

    pub fn readdir(&self, dir_ino: u64) -> Result<Vec<DirEntryItem>, DufsError> {
        let dir_path = {
            let state = self.state.lock().unwrap();
            if let Some(cached) = state.dir_cache.get(&dir_ino) {
                if cached.fetched_at.elapsed() < DIR_CACHE_TTL {
                    return Ok(cached.entries.clone());
                }
            }
            state
                .ino_to_node
                .get(&dir_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("dir ino={}", dir_ino)))?
        };

        let client = self.client();
        let remote_entries = client.list_dir(&dir_path)?;

        let mut state = self.state.lock().unwrap();
        let mut items = Vec::with_capacity(remote_entries.len());
        for entry in &remote_entries {
            let ino = state.upsert_entry(entry);
            items.push(DirEntryItem {
                ino,
                name: entry.name.clone(),
                is_dir: entry.is_dir,
            });
        }
        state.dir_cache.insert(
            dir_ino,
            CachedDir {
                entries: items.clone(),
                fetched_at: Instant::now(),
            },
        );
        Ok(items)
    }

    /// Allocate a local inode for a newly created file without immediately uploading it.
    pub fn alloc_pending_file(&self, parent_ino: u64, name: &str) -> Result<NodeMeta, DufsError> {
        let parent_path = {
            let state = self.state.lock().unwrap();
            state
                .ino_to_node
                .get(&parent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("parent ino={}", parent_ino)))?
        };
        let child_path = join_remote_path(&parent_path, name);
        if is_trash_path(&child_path) {
            return Err(DufsError::Forbidden("远端网盘禁止创建系统垃圾文件".to_string()));
        }
        let mut state = self.state.lock().unwrap();
        state.dir_cache.remove(&parent_ino);
        Ok(state.alloc_local_node(child_path, false))
    }

    /// Update cached node size & mtime in memory (used by buffered write backends like macOS NFSv3).
    pub fn update_node_size(&self, ino: u64, new_size: u64) -> Result<NodeMeta, DufsError> {
        let mut state = self.state.lock().unwrap();
        if let Some(node) = state.ino_to_node.get_mut(&ino) {
            node.size = new_size;
            node.modified = SystemTime::now();
            return Ok(node.clone());
        }
        Err(DufsError::NotFound(format!("ino={}", ino)))
    }

    /// Invalidate cached directory listing for the parent of `remote_path`.
    pub fn invalidate_parent_dir(&self, remote_path: &str) {
        let parent_path = parent_remote_path(remote_path);
        let mut state = self.state.lock().unwrap();
        if let Some(&parent_ino) = state.path_to_ino.get(&parent_path) {
            state.dir_cache.remove(&parent_ino);
        }
    }

    pub fn open(&self, ino: u64, write_mode: bool, truncate: bool) -> Result<u64, DufsError> {
        let meta = self.getattr(ino)?;
        if meta.is_dir {
            return Err(DufsError::Forbidden(meta.path));
        }

        let kind = if write_mode {
            let mut temp = NamedTempFile::new()?;
            if !truncate && meta.size > 0 {
                let client = self.client();
                if let Err(e) = client.download_to_writer(&meta.path, temp.as_file_mut()) {
                    // If file does not exist yet on server (newly created), keep empty temp file
                    if !matches!(e, DufsError::NotFound(_)) {
                        return Err(e);
                    }
                }
                temp.as_file_mut().flush()?;
            }
            HandleKind::Writable {
                temp_file: temp,
                dirty: truncate,
            }
        } else {
            HandleKind::ReadOnly { read_cache: None }
        };

        let fh = {
            let mut state = self.state.lock().unwrap();
            let fh = state.next_fh;
            state.next_fh += 1;
            if truncate {
                if let Some(n) = state.ino_to_node.get_mut(&ino) {
                    n.size = 0;
                    n.modified = SystemTime::now();
                }
            }
            fh
        };

        let mut handles = self.handles.lock().unwrap();
        handles.insert(fh, OpenHandle { ino, kind });
        Ok(fh)
    }

    pub fn create(&self, parent_ino: u64, name: &str) -> Result<(NodeMeta, u64), DufsError> {
        let parent_path = {
            let state = self.state.lock().unwrap();
            state
                .ino_to_node
                .get(&parent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("parent ino={}", parent_ino)))?
        };
        let child_path = join_remote_path(&parent_path, name);
        if is_trash_path(&child_path) {
            return Err(DufsError::Forbidden("远端网盘禁止创建回收站目录".to_string()));
        }
        let temp = NamedTempFile::new()?;

        let (meta, fh) = {
            let mut state = self.state.lock().unwrap();
            let meta = state.alloc_local_node(child_path, false);
            let fh = state.next_fh;
            state.next_fh += 1;
            state.dir_cache.remove(&parent_ino);
            (meta, fh)
        };

        let mut handles = self.handles.lock().unwrap();
        handles.insert(
            fh,
            OpenHandle {
                ino: meta.ino,
                kind: HandleKind::Writable {
                    temp_file: temp,
                    dirty: true,
                },
            },
        );
        Ok((meta, fh))
    }

    pub fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, DufsError> {
        let meta = self.getattr(ino)?;
        if offset >= meta.size && meta.size > 0 {
            return Ok(Vec::new());
        }

        // Check if this is a writable handle (read from local temp file) or read-only handle
        {
            let mut handles = self.handles.lock().unwrap();
            if let Some(handle) = handles.get_mut(&fh) {
                match &mut handle.kind {
                    HandleKind::Writable { temp_file, .. } => {
                        let f = temp_file.as_file_mut();
                        f.seek(SeekFrom::Start(offset))?;
                        let mut buf = vec![0u8; size as usize];
                        let n = f.read(&mut buf)?;
                        buf.truncate(n);
                        return Ok(buf);
                    }
                    HandleKind::ReadOnly { read_cache } => {
                        if let Some(cache) = read_cache {
                            let cache_end = cache.offset + cache.data.len() as u64;
                            if offset >= cache.offset && offset < cache_end {
                                let start = (offset - cache.offset) as usize;
                                let avail = (cache_end - offset) as usize;
                                let to_copy = avail.min(size as usize);
                                if to_copy == size as usize || cache_end >= meta.size {
                                    return Ok(cache.data[start..start + to_copy].to_vec());
                                }
                            }
                        }
                    }
                }
            }
        }

        // Fetch from remote with read-ahead
        let fetch_len = (size as u64).max(READ_AHEAD_SIZE);
        let client = self.client();
        let data = client.read_range(&meta.path, offset, fetch_len)?;
        let out_len = (size as usize).min(data.len());
        let out = data[..out_len].to_vec();

        // Populate read-ahead cache
        let mut handles = self.handles.lock().unwrap();
        if let Some(handle) = handles.get_mut(&fh) {
            if let HandleKind::ReadOnly { read_cache } = &mut handle.kind {
                *read_cache = Some(ReadCache { offset, data });
            }
        }
        Ok(out)
    }

    pub fn write(&self, ino: u64, fh: u64, offset: u64, data: &[u8]) -> Result<u32, DufsError> {
        let new_end = offset + data.len() as u64;
        {
            let mut handles = self.handles.lock().unwrap();
            let handle = handles
                .get_mut(&fh)
                .ok_or_else(|| DufsError::NotFound(format!("fh={}", fh)))?;
            match &mut handle.kind {
                HandleKind::Writable { temp_file, dirty } => {
                    let f = temp_file.as_file_mut();
                    f.seek(SeekFrom::Start(offset))?;
                    f.write_all(data)?;
                    *dirty = true;
                }
                HandleKind::ReadOnly { .. } => {
                    return Err(DufsError::Forbidden("只读句柄不允许写入".to_string()));
                }
            }
        }

        let mut state = self.state.lock().unwrap();
        if let Some(node) = state.ino_to_node.get_mut(&ino) {
            if new_end > node.size {
                node.size = new_end;
            }
            node.modified = SystemTime::now();
        }
        Ok(data.len() as u32)
    }

    pub fn truncate(&self, ino: u64, new_size: u64) -> Result<NodeMeta, DufsError> {
        // Check if there is an open writable handle for this inode
        let mut handled_open = false;
        {
            let mut handles = self.handles.lock().unwrap();
            for handle in handles.values_mut() {
                if handle.ino == ino {
                    if let HandleKind::Writable { temp_file, dirty } = &mut handle.kind {
                        temp_file.as_file_mut().set_len(new_size)?;
                        *dirty = true;
                        handled_open = true;
                    }
                }
            }
        }

        let meta = self.getattr(ino)?;
        if !handled_open && new_size == 0 {
            let client = self.client();
            client.upload_bytes(&meta.path, Vec::new())?;
        }

        let mut state = self.state.lock().unwrap();
        if let Some(node) = state.ino_to_node.get_mut(&ino) {
            node.size = new_size;
            node.modified = SystemTime::now();
            return Ok(node.clone());
        }
        Err(DufsError::NotFound(format!("ino={}", ino)))
    }

    pub fn flush(&self, ino: u64, fh: u64) -> Result<(), DufsError> {
        let remote_path = self.getattr(ino)?.path;
        let mut handles = self.handles.lock().unwrap();
        let Some(handle) = handles.get_mut(&fh) else {
            return Ok(());
        };

        if let HandleKind::Writable { temp_file, dirty } = &mut handle.kind {
            if *dirty {
                temp_file.as_file_mut().flush()?;
                let local_path = temp_file.path().to_path_buf();
                let client = self.client();
                client.upload_file(&remote_path, &local_path)?;
                *dirty = false;
                // Invalidate parent dir cache so fresh size/mtime appear
                let mut state = self.state.lock().unwrap();
                let parent_path = parent_remote_path(&remote_path);
                if let Some(&parent_ino) = state.path_to_ino.get(&parent_path) {
                    state.dir_cache.remove(&parent_ino);
                }
            }
        }
        Ok(())
    }

    pub fn release(&self, ino: u64, fh: u64) -> Result<(), DufsError> {
        if let Err(e) = self.flush(ino, fh) {
            error!("release 时上传文件失败 (ino={}): {}", ino, e);
            // Still remove handle to avoid leak
            let mut handles = self.handles.lock().unwrap();
            handles.remove(&fh);
            return Err(e);
        }
        let mut handles = self.handles.lock().unwrap();
        handles.remove(&fh);
        Ok(())
    }

    pub fn mkdir(&self, parent_ino: u64, name: &str) -> Result<NodeMeta, DufsError> {
        let parent_path = {
            let state = self.state.lock().unwrap();
            state
                .ino_to_node
                .get(&parent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("parent ino={}", parent_ino)))?
        };
        let child_path = join_remote_path(&parent_path, name);
        if is_trash_path(&child_path) {
            return Err(DufsError::Forbidden("远端网盘禁止创建回收站目录".to_string()));
        }
        let client = self.client();
        client.mkdir(&child_path)?;

        let mut state = self.state.lock().unwrap();
        state.dir_cache.remove(&parent_ino);
        Ok(state.alloc_local_node(child_path, true))
    }

    pub fn unlink(&self, parent_ino: u64, name: &str) -> Result<(), DufsError> {
        let parent_path = {
            let state = self.state.lock().unwrap();
            state
                .ino_to_node
                .get(&parent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("parent ino={}", parent_ino)))?
        };
        let child_path = join_remote_path(&parent_path, name);
        let client = self.client();
        if let Err(e) = client.delete(&child_path) {
            if !matches!(e, DufsError::NotFound(_)) {
                return Err(e);
            }
        }

        let mut state = self.state.lock().unwrap();
        state.remove_path(&child_path);
        state.dir_cache.remove(&parent_ino);
        Ok(())
    }

    pub fn rmdir(&self, parent_ino: u64, name: &str) -> Result<(), DufsError> {
        self.unlink(parent_ino, name)
    }

    pub fn rename(
        &self,
        parent_ino: u64,
        name: &str,
        newparent_ino: u64,
        newname: &str,
    ) -> Result<(), DufsError> {
        let (old_path, new_path, old_ino) = {
            let state = self.state.lock().unwrap();
            let old_parent = state
                .ino_to_node
                .get(&parent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("parent ino={}", parent_ino)))?;
            let new_parent = state
                .ino_to_node
                .get(&newparent_ino)
                .map(|n| n.path.clone())
                .ok_or_else(|| DufsError::NotFound(format!("newparent ino={}", newparent_ino)))?;
            let old_p = join_remote_path(&old_parent, name);
            let new_p = join_remote_path(&new_parent, newname);
            let old_ino = state.path_to_ino.get(&old_p).copied();
            (old_p, new_p, old_ino)
        };

        if is_trash_path(&new_path) {
            return Err(DufsError::Forbidden("远端网盘禁止移入回收站目录".to_string()));
        }

        // If the source file (e.g. Dolphin's `foo.exe.part`) is still buffered in an open
        // writable handle and has not yet been uploaded to the server, upload it directly
        // to `new_path` so rename-before-close overwrites succeed cleanly in a single PUT!
        let mut uploaded_from_open_handle = false;
        if let Some(ino) = old_ino {
            let mut handles = self.handles.lock().unwrap();
            for handle in handles.values_mut() {
                if handle.ino == ino {
                    if let HandleKind::Writable { temp_file, dirty } = &mut handle.kind {
                        if *dirty {
                            temp_file.as_file_mut().flush()?;
                            let local_path = temp_file.path().to_path_buf();
                            let client = self.client();
                            client.upload_file(&new_path, &local_path)?;
                            *dirty = false;
                            uploaded_from_open_handle = true;
                            break;
                        }
                    }
                }
            }
        }

        if !uploaded_from_open_handle {
            let client = self.client();
            client.move_entry(&old_path, &new_path, true)?;
        }

        let mut state = self.state.lock().unwrap();
        state.rename_path(&old_path, &new_path);
        state.dir_cache.remove(&parent_ino);
        state.dir_cache.remove(&newparent_ino);
        info!("已重命名/移动: {} -> {}", old_path, new_path);
        Ok(())
    }
}

pub fn join_remote_path(parent: &str, name: &str) -> String {
    let p = parent.trim_end_matches('/');
    if p.is_empty() {
        format!("/{}", name.trim_start_matches('/'))
    } else {
        format!("{}/{}", p, name.trim_start_matches('/'))
    }
}

pub fn parent_remote_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

/// Prevent OS file managers (Dolphin/Finder/Explorer) from polluting remote dufs with
/// local trash or metadata junk files.
pub fn is_trash_path(path: &str) -> bool {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let first = trimmed.split('/').next().unwrap_or("");
    let last = trimmed.rsplit('/').next().unwrap_or("");

    // Top-level system/trash directories
    if first == ".Trash"
        || first.starts_with(".Trash-")
        || first == ".Trashes"
        || first == ".Spotlight-V100"
        || first == ".fseventsd"
        || first == ".TemporaryItems"
        || first.eq_ignore_ascii_case("$RECYCLE.BIN")
        || first.eq_ignore_ascii_case("System Volume Information")
    {
        return true;
    }

    // Per-directory macOS / Windows metadata junk files
    last == ".DS_Store"
        || last.starts_with("._")
        || last.eq_ignore_ascii_case("desktop.ini")
        || last.eq_ignore_ascii_case("Thumbs.db")
}
