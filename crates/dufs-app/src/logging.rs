use directories::BaseDirs;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::MakeWriter;

const MAX_LOG_SIZE_BYTES: u64 = 10 * 1024 * 1024; // 10 MB
const MAX_LOG_FILES: usize = 5;

pub fn default_log_dir() -> PathBuf {
    if let Some(base) = BaseDirs::new() {
        base.data_local_dir().join("local-drive").join("logs")
    } else {
        std::env::temp_dir().join("local-drive-logs")
    }
}

/// Read the last `max_lines` lines from the current log file for lightweight UI preview.
pub fn read_recent_logs(max_lines: usize) -> String {
    let log_path = default_log_dir().join("local-drive.log");
    let Ok(mut file) = File::open(&log_path) else {
        return "（暂无日志内容）".to_string();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    // Read at most the last 32 KiB so preview is always instantaneous
    let start = len.saturating_sub(32 * 1024);
    use std::io::{Read, Seek, SeekFrom};
    let _ = file.seek(SeekFrom::Start(start));
    let mut buf = String::new();
    let _ = file.read_to_string(&mut buf);
    let lines: Vec<&str> = buf.lines().collect();
    let skip = lines.len().saturating_sub(max_lines);
    let tail = lines[skip..].join("\n");
    if tail.trim().is_empty() {
        "（暂无日志内容）".to_string()
    } else {
        tail
    }
}

struct RotatingFileInner {
    log_path: PathBuf,
    file: File,
    current_size: u64,
}

impl RotatingFileInner {
    fn open(log_path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let current_size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            log_path,
            file,
            current_size,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        let _ = self.file.flush();
        let base = self.log_path.to_string_lossy().to_string();

        // Keep at most MAX_LOG_FILES total: current + .(1..MAX_LOG_FILES-1)
        let oldest = format!("{}.{}", base, MAX_LOG_FILES - 1);
        let _ = fs::remove_file(&oldest);

        for i in (1..MAX_LOG_FILES - 1).rev() {
            let src = format!("{}.{}", base, i);
            let dst = format!("{}.{}", base, i + 1);
            if fs::metadata(&src).is_ok() {
                let _ = fs::rename(&src, &dst);
            }
        }

        let first_backup = format!("{}.1", base);
        let _ = fs::rename(&self.log_path, &first_backup);

        self.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.log_path)?;
        self.current_size = 0;
        Ok(())
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.current_size + (buf.len() as u64) > MAX_LOG_SIZE_BYTES {
            let _ = self.rotate();
        }
        let n = self.file.write(buf)?;
        self.current_size += n as u64;
        Ok(n)
    }
}

#[derive(Clone)]
struct RotatingFileWriter {
    inner: Arc<Mutex<RotatingFileInner>>,
}

struct LockedWriter<'a> {
    inner: &'a Mutex<RotatingFileInner>,
}

impl<'a> Write for LockedWriter<'a> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut guard) = self.inner.lock() {
            guard.write_bytes(buf)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut guard) = self.inner.lock() {
            guard.file.flush()
        } else {
            Ok(())
        }
    }
}

impl<'a> MakeWriter<'a> for RotatingFileWriter {
    type Writer = LockedWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LockedWriter { inner: &self.inner }
    }
}

pub fn init_logging() {
    let log_path = default_log_dir().join("local-drive.log");
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    match RotatingFileInner::open(log_path) {
        Ok(inner) => {
            let writer = RotatingFileWriter {
                inner: Arc::new(Mutex::new(inner)),
            };
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_ansi(false)
                .with_writer(writer)
                .try_init();
        }
        Err(_) => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_ansi(false)
                .try_init();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_and_caps_file_count() {
        let dir = std::env::temp_dir().join(format!("ld_log_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log_path = dir.join("local-drive.log");
        let mut inner = RotatingFileInner::open(log_path.clone()).unwrap();

        for _ in 0..7 {
            inner.rotate().unwrap();
            inner.write_bytes(b"hello log\n").unwrap();
        }

        assert!(log_path.exists());
        assert!(dir.join("local-drive.log.1").exists());
        assert!(dir.join("local-drive.log.4").exists());
        assert!(!dir.join("local-drive.log.5").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
