use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use tracing::{debug, warn};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

#[cfg(windows)]
use std::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcCommand {
    SwitchAccount(String),
    Refresh,
    ShowWindow,
    OpenDolphin,
    Quit,
}

#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("local-drive.sock")
    } else {
        PathBuf::from("/tmp/local-drive.sock")
    }
}

#[cfg(windows)]
fn port_file_path() -> PathBuf {
    if let Some(base) = directories::BaseDirs::new() {
        let dir = base.data_local_dir().join("local-drive");
        let _ = std::fs::create_dir_all(&dir);
        dir.join("ipc.port")
    } else {
        PathBuf::from("local-drive-ipc.port")
    }
}

/// Check whether a detached `local-drive mount` daemon is currently alive and listening.
pub fn is_daemon_running() -> bool {
    #[cfg(unix)]
    {
        UnixStream::connect(socket_path()).is_ok()
    }
    #[cfg(windows)]
    {
        let Ok(port_str) = std::fs::read_to_string(port_file_path()) else {
            return false;
        };
        let Ok(port) = port_str.trim().parse::<u16>() else {
            return false;
        };
        TcpStream::connect(("127.0.0.1", port)).is_ok()
    }
}

pub fn cleanup_ipc_endpoint() {
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(socket_path());
    }
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(port_file_path());
    }
}

#[cfg(unix)]
pub fn send_command(cmd: &IpcCommand) -> anyhow::Result<()> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path)?;
    let line = serde_json::to_string(cmd)?;
    writeln!(stream, "{}", line)?;
    stream.flush()?;
    Ok(())
}

#[cfg(windows)]
pub fn send_command(cmd: &IpcCommand) -> anyhow::Result<()> {
    let port_str = std::fs::read_to_string(port_file_path())?;
    let port: u16 = port_str.trim().parse()?;
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    let line = serde_json::to_string(cmd)?;
    writeln!(stream, "{}", line)?;
    stream.flush()?;
    Ok(())
}

#[cfg(unix)]
pub fn spawn_ipc_listener<F>(on_cmd: F)
where
    F: Fn(IpcCommand) + Send + 'static,
{
    std::thread::spawn(move || {
        let path = socket_path();
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        let listener = match UnixListener::bind(&path) {
            Ok(l) => l,
            Err(e) => {
                warn!("IPC 监听启动失败 ({:?}): {}", path, e);
                return;
            }
        };
        debug!("IPC 监听已启动: {:?}", path);

        for stream in listener.incoming() {
            match stream {
                Ok(s) => {
                    let reader = BufReader::new(s);
                    for line in reader.lines().flatten() {
                        if let Ok(cmd) = serde_json::from_str::<IpcCommand>(&line) {
                            on_cmd(cmd);
                        }
                    }
                }
                Err(e) => {
                    warn!("IPC 连接错误: {}", e);
                }
            }
        }
    });
}

#[cfg(windows)]
pub fn spawn_ipc_listener<F>(on_cmd: F)
where
    F: Fn(IpcCommand) + Send + 'static,
{
    std::thread::spawn(move || {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(e) => {
                warn!("Windows IPC 监听启动失败: {}", e);
                return;
            }
        };
        if let Ok(addr) = listener.local_addr() {
            let _ = std::fs::write(port_file_path(), addr.port().to_string());
            debug!("Windows IPC 监听已启动: 127.0.0.1:{}", addr.port());
        }

        for stream in listener.incoming() {
            if let Ok(s) = stream {
                let reader = BufReader::new(s);
                for line in reader.lines().flatten() {
                    if let Ok(cmd) = serde_json::from_str::<IpcCommand>(&line) {
                        on_cmd(cmd);
                    }
                }
            }
        }
    });
}
