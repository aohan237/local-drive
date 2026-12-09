#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
mod dolphin;
mod gui;
mod ipc;
mod logging;
mod platform;
mod service;
#[cfg(target_os = "linux")]
mod tray_linux;

use anyhow::Result;
use clap::{Parser, Subcommand};
use dufs_core::{AccountStore, DEFAULT_SERVER_URL};
use dufs_fs::{DufsVfs, MountHandle};
use ipc::{send_command, spawn_ipc_listener, IpcCommand};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{error, info};

#[derive(Parser)]
#[command(
    name = "local-drive",
    version,
    about = "Local Drive — 跨平台轻量文件浏览器挂载插件（支持 Dolphin / Finder / Explorer）"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动图形界面与 KDE 系统托盘（默认行为）
    Gui,
    /// 前台挂载 FUSE3 网盘目录（适合终端或 systemd 服务）
    Mount {
        /// 挂载路径（默认读取配置 ~/DufsDisk）
        #[arg(short, long)]
        mountpoint: Option<PathBuf>,
        /// 挂载后自动在 Dolphin 中打开
        #[arg(long)]
        open: bool,
    },
    /// 账号管理（添加 / 列表 / 切换 / 删除 / 测试）
    Account {
        #[command(subcommand)]
        action: AccountCmd,
    },
    /// 文件浏览器集成（Linux Dolphin 侧边栏/右键菜单，或直接打开网盘）
    #[cfg(target_os = "linux")]
    Dolphin {
        #[command(subcommand)]
        action: DolphinCmd,
    },
    /// 管理开机静默后台服务（Linux systemd / macOS LaunchAgent / Windows 启动项）
    Service {
        #[command(subcommand)]
        action: ServiceCmd,
    },
    /// 彻底卸载程序（停止服务、卸载网盘、移除系统集成与安装文件）
    Uninstall {
        /// 同时清除已保存的账号配置与密钥库密码
        #[arg(long)]
        purge: bool,
    },
    /// 通知正在运行的实例刷新目录缓存
    Refresh,
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// 安装并立即启动后台静默服务（开机自启，无需打开窗口）
    Install,
    /// 启动已安装的后台服务
    Start,
    /// 停止正在运行的后台服务并卸载网盘
    Stop,
    /// 查看后台服务运行状态
    Status,
    /// 停止并卸载后台静默服务
    Uninstall,
}

#[derive(Subcommand)]
enum AccountCmd {
    /// 添加一个新账号（密码安全存入系统密钥库）
    Add {
        /// 账号显示名称
        #[arg(short, long)]
        name: String,
        /// dufs 服务地址
        #[arg(short, long, default_value = DEFAULT_SERVER_URL)]
        url: String,
        /// 用户名（留空表示匿名）
        #[arg(short = 'U', long, default_value = "")]
        username: String,
        /// 密码（不传则交互式安全输入）
        #[arg(short, long)]
        password: Option<String>,
        /// 添加后立即设为当前活动账号
        #[arg(long, default_value_t = true)]
        active: bool,
    },
    /// 列出所有已保存账号
    List,
    /// 切换当前使用的账号（若挂载实例运行中，将热切换）
    Switch {
        /// 账号名称或 ID
        key: String,
    },
    /// 删除已保存的账号
    Remove {
        /// 账号名称或 ID
        key: String,
    },
    /// 测试当前活动账号（或指定账号）的连接与认证
    Test {
        /// 账号名称或 ID（省略则测试当前活动账号）
        key: Option<String>,
    },
}

#[cfg(target_os = "linux")]
#[derive(Subcommand)]
enum DolphinCmd {
    /// 安装 Dolphin 侧边栏「Dufs 网盘」入口与右键服务菜单
    Install,
    /// 卸载 Dolphin 侧边栏入口与右键服务菜单
    Uninstall,
    /// 在 Dolphin 中打开当前挂载目录
    Open,
}

fn main() -> Result<()> {
    logging::init_logging();

    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Gui) {
        Commands::Gui => {
            gui::run_gui()?;
        }
        Commands::Mount { mountpoint, open } => {
            run_foreground_mount(mountpoint, open)?;
        }
        Commands::Account { action } => {
            handle_account_cmd(action)?;
        }
        #[cfg(target_os = "linux")]
        Commands::Dolphin { action } => {
            handle_dolphin_cmd(action)?;
        }
        Commands::Service { action } => match action {
            ServiceCmd::Install => {
                let p = service::enable_autostart()?;
                let _ = service::spawn_mount_daemon();
                println!("已开启开机自动启动: {:?}", p);
            }
            ServiceCmd::Start => {
                service::spawn_mount_daemon()?;
                println!("后台挂载服务已启动。");
            }
            ServiceCmd::Stop => {
                service::stop_mount_daemon()?;
                println!("后台挂载服务已停止并卸载网盘。");
            }
            ServiceCmd::Status => {
                let autostart = service::is_autostart_enabled();
                let active = service::is_service_active();
                println!(
                    "网盘服务状态：开机自启={}，运行中={}",
                    if autostart { "已开启" } else { "未开启" },
                    if active { "是" } else { "否" }
                );
            }
            ServiceCmd::Uninstall => {
                service::disable_autostart()?;
                println!("已取消开机自动启动（当前已连接的网盘不受影响）。");
            }
        },
        Commands::Uninstall { purge } => {
            service::uninstall_everything(purge)?;
            println!("已彻底卸载 local-drive（已停止服务、断开挂载并移除系统集成）。");
        }
        Commands::Refresh => {
            if send_command(&IpcCommand::Refresh).is_ok() {
                println!("已通知运行中的 local-drive 刷新目录缓存。");
            } else {
                println!("未检测到正在运行的 local-drive 实例。");
            }
        }
    }

    Ok(())
}

fn handle_account_cmd(action: AccountCmd) -> Result<()> {
    let mut store = AccountStore::load()?;
    match action {
        AccountCmd::Add {
            name,
            url,
            username,
            password,
            active,
        } => {
            let pwd = if username.trim().is_empty() {
                None
            } else if let Some(p) = password {
                Some(p)
            } else {
                let p = rpassword::prompt_password("请输入密码: ")?;
                Some(p)
            };

            let profile = store.add_account(name, url, username, pwd, active)?;
            println!(
                "已保存账号「{}」 (ID: {}, 服务: {})",
                profile.name, profile.id, profile.server_url
            );
            if active {
                let _ = send_command(&IpcCommand::SwitchAccount(profile.id));
            }
        }
        AccountCmd::List => {
            let active_id = store.config().active_account_id.clone();
            if store.list_accounts().is_empty() {
                println!("暂无已保存账号。使用 `dufs-disk account add` 或运行 `dufs-disk` 图形界面添加。");
                return Ok(());
            }
            for acc in store.list_accounts() {
                let mark = if active_id.as_deref() == Some(&acc.id) {
                    "*"
                } else {
                    " "
                };
                let user = if acc.anonymous {
                    "<匿名>"
                } else {
                    &acc.username
                };
                println!("{} {}  [{} @ {}]  (id={})", mark, acc.name, user, acc.server_url, acc.id);
            }
        }
        AccountCmd::Switch { key } => {
            let profile = store.switch_active(&key)?;
            println!("已切换当前活动账号为「{}」", profile.name);
            if send_command(&IpcCommand::SwitchAccount(profile.id)).is_ok() {
                println!("已通知运行中的挂载实例热切换。");
            }
        }
        AccountCmd::Remove { key } => {
            let removed = store.remove_account(&key)?;
            println!("已删除账号「{}」", removed.name);
        }
        AccountCmd::Test { key } => {
            let (profile, client) = if let Some(k) = key {
                let p = store
                    .find_by_name_or_id(&k)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("未找到账号 '{}'", k))?;
                let c = store.build_client(&p)?;
                (p, c)
            } else {
                store.build_active_client()?
            };
            client.test_connection()?;
            println!(
                "连接成功！账号「{}」已通过 {} 认证。",
                profile.name, profile.server_url
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn handle_dolphin_cmd(action: DolphinCmd) -> Result<()> {
    let store = AccountStore::load()?;
    let mp = &store.config().mount_point;
    match action {
        DolphinCmd::Install => {
            let exe = std::env::current_exe()?;
            let places = dolphin::install_dolphin_places(mp, "Local Drive")?;
            let menu = dolphin::install_dolphin_service_menu(&exe)?;
            println!("Dolphin 集成安装完成：");
            println!("  - 侧边栏书签: {:?}", places);
            println!("  - 右键服务菜单: {:?}", menu);
            println!("  - 挂载目录: {:?}", mp);
        }
        DolphinCmd::Uninstall => {
            dolphin::uninstall_dolphin_places()?;
            dolphin::uninstall_dolphin_service_menu()?;
            println!("已卸载 Dolphin 侧边栏入口与右键服务菜单。");
        }
        DolphinCmd::Open => {
            dolphin::open_in_dolphin(mp)?;
        }
    }
    Ok(())
}

fn run_foreground_mount(mountpoint: Option<PathBuf>, open: bool) -> Result<()> {
    // Single-instance guard: never spawn duplicate mount daemons
    if ipc::is_daemon_running() {
        info!("已有 local-drive 挂载进程在运行，跳过重复启动");
        return Ok(());
    }

    let store = AccountStore::load()?;
    let (profile, client) = store.build_active_client()?;
    client.test_connection()?;

    let raw_mp = mountpoint.unwrap_or_else(|| store.config().mount_point.clone());
    let mp = platform::resolve_mount_point(&raw_mp, profile.drive_label());
    let vfs = Arc::new(DufsVfs::new(client));
    let handle = MountHandle::mount(vfs.clone(), &mp)?;
    handle.set_label(profile.drive_label());

    if let Ok(exe) = std::env::current_exe() {
        let _ = platform::install_file_manager_integration(&mp, &exe, profile.drive_label());
    }
    info!("已挂载 Local Drive：账号「{}」 -> {:?}", profile.display_name(), mp);

    // Background auto-refresh + verify + notify file manager without blocking startup
    {
        let vfs_bg = vfs.clone();
        let mp_bg = mp.clone();
        std::thread::spawn(move || match vfs_bg.refresh_and_verify() {
            Ok(n) => {
                platform::notify_file_manager_refresh(&mp_bg);
                info!("后台自动刷新完成，共加载 {} 个文件/目录", n);
            }
            Err(e) => error!("后台自动刷新失败: {}", e),
        });
    }

    if open {
        let _ = platform::open_in_file_manager(&mp);
    }

    let running = Arc::new(AtomicBool::new(true));
    let r_ctrlc = running.clone();
    let _ = ctrlc::set_handler(move || {
        r_ctrlc.store(false, Ordering::SeqCst);
    });

    let vfs_ipc = vfs.clone();
    let r_ipc = running.clone();
    let current_mp = Arc::new(std::sync::Mutex::new(mp.clone()));
    let current_mp_ipc = current_mp.clone();
    let handle = Arc::new(std::sync::Mutex::new(Some(handle)));
    let handle_ipc = handle.clone();
    spawn_ipc_listener(move |cmd| match cmd {
        IpcCommand::SwitchAccount(key) => {
            if let Ok(mut s) = AccountStore::load() {
                if let Ok(p) = s.switch_active(&key) {
                    match s.build_client(&p) {
                        Ok(new_client) => {
                            if let Err(e) = new_client.test_connection() {
                                error!("热切换账号认证失败: {}", e);
                            } else {
                                vfs_ipc.switch_client(new_client);
                                let label = p.drive_label().to_string();
                                let new_mp = platform::resolve_mount_point(
                                    &s.config().mount_point,
                                    &label,
                                );

                                // Check if mount path changed (e.g. different remark on Linux/macOS)
                                let mut mp_guard = current_mp_ipc.lock().unwrap();
                                if *mp_guard != new_mp {
                                    let _ = platform::uninstall_file_manager_integration(Some(&*mp_guard));
                                    if let Ok(mut h_guard) = handle_ipc.lock() {
                                        if let Some(old_h) = h_guard.take() {
                                            old_h.unmount();
                                        }
                                        match MountHandle::mount(vfs_ipc.clone(), &new_mp) {
                                            Ok(new_h) => {
                                                new_h.set_label(&label);
                                                *h_guard = Some(new_h);
                                                *mp_guard = new_mp.clone();
                                            }
                                            Err(e) => error!("切换挂载路径失败: {}", e),
                                        }
                                    }
                                } else if let Ok(h_guard) = handle_ipc.lock() {
                                    if let Some(ref h) = *h_guard {
                                        h.set_label(&label);
                                    }
                                }

                                let active_mp = mp_guard.clone();
                                drop(mp_guard);

                                if let Ok(exe) = std::env::current_exe() {
                                    let _ = platform::install_file_manager_integration(
                                        &active_mp, &exe, &label,
                                    );
                                }
                                let vfs_bg = vfs_ipc.clone();
                                let pname = p.display_name().to_string();
                                std::thread::spawn(move || match vfs_bg.refresh_and_verify() {
                                    Ok(n) => {
                                        platform::notify_file_manager_refresh(&active_mp);
                                        info!("热切换至「{}」并刷新完成，共 {} 项", pname, n);
                                    }
                                    Err(e) => error!("热切换后后台刷新失败: {}", e),
                                });
                            }
                        }
                        Err(e) => error!("构建新账号客户端失败: {}", e),
                    }
                }
            }
        }
        IpcCommand::Refresh => {
            let vfs_bg = vfs_ipc.clone();
            let mp_bg = current_mp_ipc.lock().unwrap().clone();
            std::thread::spawn(move || match vfs_bg.refresh_and_verify() {
                Ok(n) => {
                    platform::notify_file_manager_refresh(&mp_bg);
                    info!("后台刷新完成，共 {} 项", n);
                }
                Err(e) => error!("后台刷新失败: {}", e),
            });
        }
        IpcCommand::OpenDolphin => {
            let mp_now = current_mp_ipc.lock().unwrap().clone();
            let _ = platform::open_in_file_manager(&mp_now);
        }
        IpcCommand::Quit => r_ipc.store(false, Ordering::SeqCst),
        IpcCommand::ShowWindow => {}
    });

    while running.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    if let Ok(mut guard) = handle.lock() {
        if let Some(h) = guard.take() {
            h.unmount();
        }
    }
    ipc::cleanup_ipc_endpoint();
    info!("后台挂载进程已安全卸载退出");
    Ok(())
}
