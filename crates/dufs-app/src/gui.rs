use crate::ipc::{send_command, spawn_ipc_listener, IpcCommand};
use crate::platform;
use crate::service;
#[cfg(target_os = "linux")]
use crate::tray_linux::{start_tray, DufsTray, TraySnapshot};
use dufs_core::{AccountProfile, AccountStore, DufsClient, DEFAULT_SERVER_URL};
use dufs_fs::{DufsVfs, MountHandle};
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info};

const BUSY_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);

pub enum AppAction {
    SwitchAccount(String),
    Refresh,
    VerifyAndActivateDone {
        op_id: u64,
        profile_id: String,
        account_name: String,
        server_url: String,
        username: String,
        password: Option<String>,
        result: Result<(), String>,
    },
    MountDone {
        op_id: u64,
        account_name: String,
        result: Result<MountHandle, String>,
    },
    RefreshDone {
        account_name: String,
        result: Result<usize, String>,
    },
    OpenDolphin,
    ToggleMount,
    ShowWindow,
    Quit,
}

#[derive(Default)]
struct AccountForm {
    editing_id: Option<String>,
    name: String,
    server_url: String,
    username: String,
    password: String,
    show_password: bool,
}

impl AccountForm {
    fn new_blank() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            server_url: DEFAULT_SERVER_URL.to_string(),
            username: String::new(),
            password: String::new(),
            show_password: false,
        }
    }

    fn from_profile(profile: &AccountProfile, existing_password: Option<String>) -> Self {
        Self {
            editing_id: Some(profile.id.clone()),
            name: profile.name.clone(),
            server_url: profile.server_url.clone(),
            username: profile.username.clone(),
            password: existing_password.unwrap_or_default(),
            show_password: false,
        }
    }
}

pub struct DufsDesktopApp {
    store: AccountStore,
    form: AccountForm,
    mount_point_input: String,
    status_message: String,
    status_is_error: bool,
    busy: bool,
    busy_since: Option<Instant>,
    active_op_id: u64,
    using_background_service: bool,
    confirm_uninstall: bool,
    show_log_preview: bool,
    log_preview_text: String,
    mount_handle: Option<MountHandle>,
    #[cfg(target_os = "linux")]
    tray_handle: Option<ksni::Handle<DufsTray>>,
    rx: Receiver<AppAction>,
    tx: Sender<AppAction>,
    egui_ctx: egui::Context,
}

impl DufsDesktopApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_cjk_fonts(&cc.egui_ctx);

        let store = AccountStore::load().unwrap_or_else(|e| {
            error!("加载配置失败，使用默认配置: {}", e);
            AccountStore::load_from_dir(std::path::Path::new("/tmp/local-drive-config"))
                .expect("fallback config")
        });

        let mount_point_input = store.config().mount_point.to_string_lossy().to_string();
        let form = if let Some(active) = store.active_account() {
            let pwd = store.get_password(&active.id).ok().flatten();
            AccountForm::from_profile(active, pwd)
        } else {
            AccountForm::new_blank()
        };

        let (tx, rx) = mpsc::channel::<AppAction>();
        service::upgrade_installed_service_if_needed();
        let using_background_service = service::is_service_active();

        // Only bind IPC listener if background mount service is not already owning the socket
        if !using_background_service {
            let ipc_tx = tx.clone();
            let ctx_clone = cc.egui_ctx.clone();
            spawn_ipc_listener(move |cmd| {
                let action = match cmd {
                    IpcCommand::SwitchAccount(name) => AppAction::SwitchAccount(name),
                    IpcCommand::Refresh => AppAction::Refresh,
                    IpcCommand::ShowWindow => AppAction::ShowWindow,
                    IpcCommand::OpenDolphin => AppAction::OpenDolphin,
                    IpcCommand::Quit => AppAction::Quit,
                };
                let _ = ipc_tx.send(action);
                ctx_clone.request_repaint();
            });
        }

        let mut app = Self {
            store,
            form,
            mount_point_input,
            status_message: if using_background_service {
                "后台网盘服务运行中，可直接切换账号或打开网盘。".to_string()
            } else {
                "输入用户名和密码，点击「连接并使用」即可。".to_string()
            },
            status_is_error: false,
            busy: false,
            busy_since: None,
            active_op_id: 0,
            using_background_service,
            confirm_uninstall: false,
            show_log_preview: false,
            log_preview_text: String::new(),
            mount_handle: None,
            #[cfg(target_os = "linux")]
            tray_handle: None,
            rx,
            tx,
            egui_ctx: cc.egui_ctx.clone(),
        };

        // Auto-mount if not already served by background systemd service
        if !app.using_background_service
            && app.store.config().auto_mount
            && app.store.active_account().is_some()
        {
            if let Some(active) = app.store.active_account().cloned() {
                app.verify_and_activate_profile(active);
            }
        }

        #[cfg(target_os = "linux")]
        if !app.using_background_service {
            let snap = app.tray_snapshot();
            app.tray_handle = Some(start_tray(snap, app.tx.clone()));
        }

        app
    }

    fn is_mounted(&self) -> bool {
        self.using_background_service || self.mount_handle.is_some()
    }

    fn status_line(&self) -> String {
        if let Some(acc) = self.store.active_account() {
            if self.is_mounted() {
                format!("已连接：{}", acc.display_name())
            } else {
                format!("未连接：{}", acc.display_name())
            }
        } else {
            "未登录账号".to_string()
        }
    }

    #[cfg(target_os = "linux")]
    fn tray_snapshot(&self) -> TraySnapshot {
        TraySnapshot {
            mounted: self.is_mounted(),
            active_account_id: self.store.config().active_account_id.clone(),
            status_line: self.status_line(),
            accounts: self.store.list_accounts().to_vec(),
        }
    }

    fn sync_tray(&self) {
        #[cfg(target_os = "linux")]
        if let Some(ref handle) = self.tray_handle {
            let snap = self.tray_snapshot();
            handle.update(move |tray| {
                tray.snapshot = snap;
            });
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = msg.into();
        self.status_is_error = is_error;
    }

    fn effective_mount_point(&self) -> PathBuf {
        let label = self
            .store
            .active_account()
            .map(|a| a.drive_label())
            .unwrap_or("Local Drive");
        platform::resolve_mount_point(&self.store.config().mount_point, label)
    }

    /// Ensure OS file manager sidebar integration in a background thread so UI never blocks.
    fn ensure_file_manager_integrated(&self, label: &str) {
        let mp = platform::resolve_mount_point(&self.store.config().mount_point, label);
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("local-drive"));
        let label_owned = label.to_string();
        std::thread::spawn(move || {
            let _ = platform::install_file_manager_integration(&mp, &exe, &label_owned);
        });
    }

    /// Validate credentials in a background thread; if OK, automatically save, mount/switch, and refresh Dolphin.
    fn verify_and_activate_profile(&mut self, profile: AccountProfile) {
        let password = if profile.anonymous {
            None
        } else {
            self.store.get_password(&profile.id).ok().flatten()
        };
        self.spawn_verify_and_activate(
            profile.id,
            profile.name,
            profile.server_url,
            profile.username,
            password,
        );
    }

    fn begin_busy(&mut self, msg: String) -> u64 {
        self.active_op_id = self.active_op_id.wrapping_add(1);
        self.busy = true;
        self.busy_since = Some(Instant::now());
        self.set_status(msg, false);
        self.active_op_id
    }

    fn cancel_busy(&mut self, msg: impl Into<String>, is_error: bool) {
        self.active_op_id = self.active_op_id.wrapping_add(1);
        self.busy = false;
        self.busy_since = None;
        self.set_status(msg, is_error);
    }

    fn spawn_verify_and_activate(
        &mut self,
        profile_id: String,
        account_name: String,
        server_url: String,
        username: String,
        password: Option<String>,
    ) {
        let display = if !account_name.trim().is_empty() {
            account_name.clone()
        } else if !username.trim().is_empty() {
            username.clone()
        } else {
            "默认账号".to_string()
        };
        let op_id = self.begin_busy(format!("正在连接并验证账号「{}」...", display));

        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let user_opt = if username.trim().is_empty() {
                    None
                } else {
                    Some(username.trim().to_string())
                };
                let pass_opt = if user_opt.is_some() {
                    password.clone()
                } else {
                    None
                };
                DufsClient::new(&server_url, user_opt, pass_opt)
                    .and_then(|c| c.test_connection())
                    .map_err(|e| e.to_string())
            }))
            .unwrap_or_else(|_| Err("验证线程发生内部异常".to_string()));

            let _ = tx.send(AppAction::VerifyAndActivateDone {
                op_id,
                profile_id,
                account_name,
                server_url,
                username,
                password,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn complete_activate(
        &mut self,
        profile_id: String,
        account_name: String,
        server_url: String,
        username: String,
        password: Option<String>,
    ) {
        // Persist / switch active account
        let saved = if !profile_id.is_empty()
            && self.store.find_by_name_or_id(&profile_id).is_some()
        {
            self.store
                .update_account(
                    &profile_id,
                    account_name.clone(),
                    server_url.clone(),
                    username.clone(),
                    password.clone(),
                )
                .and_then(|p| self.store.switch_active(&p.id))
        } else {
            self.store.add_account(
                account_name.clone(),
                server_url.clone(),
                username.clone(),
                password.clone(),
                true,
            )
        };

        let profile = match saved {
            Ok(p) => p,
            Err(e) => {
                self.set_status(format!("保存账号失败: {}", e), true);
                return;
            }
        };

        self.form = AccountForm::from_profile(&profile, password.clone());
        let drive_label = profile.drive_label().to_string();
        let display_name = profile.display_name().to_string();
        self.ensure_file_manager_integrated(&drive_label);

        // If managed by background service, verify it is genuinely alive before delegating via IPC
        if self.using_background_service {
            if service::is_service_active()
                && send_command(&IpcCommand::SwitchAccount(profile.id.clone())).is_ok()
            {
                self.set_status(
                    format!("已自动切换至「{}」，网盘已同步刷新", display_name),
                    false,
                );
                return;
            }
            // Background service stopped or unreachable — fall back cleanly to direct mount
            self.using_background_service = false;
        }

        let client = match self.store.build_client(&profile) {
            Ok(c) => c,
            Err(e) => {
                self.set_status(format!("初始化客户端失败: {}", e), true);
                return;
            }
        };

        let mount_point = platform::resolve_mount_point(&self.store.config().mount_point, &drive_label);

        if let Some(ref handle) = self.mount_handle {
            // If mount path changed (e.g. macOS switched to an account with a different label), remount at new name
            if handle.mount_point() == mount_point {
                handle.vfs().switch_client(client);
                handle.set_label(&drive_label);
                self.sync_tray();
                self.spawn_background_refresh(display_name);
                return;
            }
            self.unmount();
        }

        // Run MountHandle::mount in a background thread so UI never freezes (especially Windows `net use`)
        let vfs = Arc::new(DufsVfs::new(client));
        let account_name = display_name.clone();
        let tx = self.tx.clone();
        let ctx = self.egui_ctx.clone();
        let op_id = self.begin_busy(format!("正在后台挂载「{}」...", account_name));

        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                MountHandle::mount(vfs, &mount_point)
                    .map(|h| {
                        h.set_label(&drive_label);
                        h
                    })
                    .map_err(|e| e.to_string())
            }))
            .unwrap_or_else(|_| Err("挂载线程发生内部异常".to_string()));
            let _ = tx.send(AppAction::MountDone {
                op_id,
                account_name,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_background_refresh(&mut self, account_name: String) {
        if self.using_background_service {
            let _ = send_command(&IpcCommand::Refresh);
            self.set_status("已通知后台服务刷新目录", false);
            return;
        }

        if let Some(ref handle) = self.mount_handle {
            let vfs = handle.vfs().clone();
            let mp = handle.mount_point().to_path_buf();
            let tx = self.tx.clone();
            let ctx = self.egui_ctx.clone();
            self.set_status(format!("正在后台加载「{}」的目录...", account_name), false);

            std::thread::spawn(move || {
                let result = vfs.refresh_and_verify().map_err(|e| e.to_string());
                if result.is_ok() {
                    platform::notify_file_manager_refresh(&mp);
                }
                let _ = tx.send(AppAction::RefreshDone {
                    account_name,
                    result,
                });
                ctx.request_repaint();
            });
        } else {
            self.set_status("当前未连接", true);
        }
    }

    fn unmount(&mut self) {
        if let Some(handle) = self.mount_handle.take() {
            handle.unmount();
            self.set_status("已断开连接", false);
        }
        self.sync_tray();
    }

    fn switch_to_account(&mut self, key: &str) {
        let Some(profile) = self.store.find_by_name_or_id(key).cloned() else {
            self.set_status(format!("未找到账号: {}", key), true);
            return;
        };
        let pwd = self.store.get_password(&profile.id).ok().flatten();
        self.form = AccountForm::from_profile(&profile, pwd);
        self.verify_and_activate_profile(profile);
    }

    fn submit_form(&mut self) {
        if self.busy {
            return;
        }
        let server_url = if self.form.server_url.trim().is_empty() {
            DEFAULT_SERVER_URL.to_string()
        } else {
            self.form.server_url.trim().to_string()
        };
        let username = self.form.username.trim().to_string();
        // Keep remark empty if user didn't enter one so drive uses default "Local Drive"
        let name = self.form.name.trim().to_string();
        let profile_id = self.form.editing_id.clone().unwrap_or_default();
        let password = if username.is_empty() {
            None
        } else {
            Some(self.form.password.clone())
        };

        self.spawn_verify_and_activate(profile_id, name, server_url, username, password);
    }

    fn process_actions(&mut self, ctx: &egui::Context) {
        // Watchdog: never stay stuck in busy state for more than 15 seconds
        if self.busy {
            if let Some(since) = self.busy_since {
                if since.elapsed() > BUSY_WATCHDOG_TIMEOUT {
                    self.cancel_busy("连接超时，请检查服务地址或网络后重试", true);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(500));
                }
            }
        }

        while let Ok(action) = self.rx.try_recv() {
            match action {
                AppAction::SwitchAccount(key) => {
                    self.switch_to_account(&key);
                }
                AppAction::Refresh => {
                    let name = self
                        .store
                        .active_account()
                        .map(|a| a.display_name().to_string())
                        .unwrap_or_else(|| "当前账号".to_string());
                    self.spawn_background_refresh(name);
                }
                AppAction::VerifyAndActivateDone {
                    op_id,
                    profile_id,
                    account_name,
                    server_url,
                    username,
                    password,
                    result,
                } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.busy = false;
                    self.busy_since = None;
                    match result {
                        Ok(()) => {
                            self.complete_activate(
                                profile_id,
                                account_name,
                                server_url,
                                username,
                                password,
                            );
                        }
                        Err(e) => {
                            let msg = if self.store.active_account().is_some() {
                                format!("连接失败（已保持当前账号不变）：{}", e)
                            } else {
                                format!("连接失败：{}", e)
                            };
                            self.set_status(msg, true);
                        }
                    }
                }
                AppAction::MountDone {
                    op_id,
                    account_name,
                    result,
                } => {
                    if op_id != self.active_op_id {
                        // Cancelled while mounting — immediately unmount stale handle if it succeeded
                        if let Ok(handle) = result {
                            handle.unmount();
                        }
                        continue;
                    }
                    self.busy = false;
                    self.busy_since = None;
                    match result {
                        Ok(handle) => {
                            let label = self
                                .store
                                .active_account()
                                .map(|a| a.drive_label().to_string())
                                .unwrap_or_else(|| "Local Drive".to_string());
                            self.mount_handle = Some(handle);
                            // Pin to Dolphin Places / macOS Finder Favorites / Windows Quick Access after mount exists
                            self.ensure_file_manager_integrated(&label);
                            self.sync_tray();
                            self.spawn_background_refresh(account_name);
                        }
                        Err(e) => {
                            self.set_status(format!("挂载失败: {}", e), true);
                            self.sync_tray();
                        }
                    }
                }
                AppAction::RefreshDone {
                    account_name,
                    result,
                } => {
                    match result {
                        Ok(count) => {
                            self.set_status(
                                format!(
                                    "已连接「{}」，加载了 {} 个文件/目录，可直接在 {} 中使用",
                                    account_name,
                                    count,
                                    platform::file_manager_name()
                                ),
                                false,
                            );
                        }
                        Err(e) => {
                            self.set_status(format!("目录加载失败：{}", e), true);
                        }
                    }
                    self.sync_tray();
                }
                AppAction::OpenDolphin => {
                    let mp = self.effective_mount_point();
                    if let Err(e) = platform::open_in_file_manager(&mp) {
                        self.set_status(
                            format!("打开 {} 失败: {}", platform::file_manager_name(), e),
                            true,
                        );
                    }
                }
                AppAction::ToggleMount => {
                    if self.is_mounted() {
                        self.unmount();
                    } else if let Some(active) = self.store.active_account().cloned() {
                        self.verify_and_activate_profile(active);
                    }
                }
                AppAction::ShowWindow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                AppAction::Quit => {
                    if !self.using_background_service {
                        self.unmount();
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }
}

impl eframe::App for DufsDesktopApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_actions(ctx);

        // Clean minimal top bar
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let badge = if self.busy {
                    egui::RichText::new("● 连接中...").color(egui::Color32::from_rgb(210, 153, 34))
                } else if self.is_mounted() {
                    egui::RichText::new("● 已连接").color(egui::Color32::from_rgb(46, 160, 67))
                } else {
                    egui::RichText::new("○ 未连接").color(egui::Color32::GRAY)
                };
                ui.label(badge.strong());
                ui.separator();
                ui.label(self.status_line());

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let open_label = format!("在 {} 中打开", platform::file_manager_name());
                    if ui
                        .add_enabled(self.is_mounted(), egui::Button::new(open_label))
                        .clicked()
                    {
                        let mp = self.effective_mount_point();
                        if let Err(e) = platform::open_in_file_manager(&mp) {
                            self.set_status(
                                format!("打开 {} 失败: {}", platform::file_manager_name(), e),
                                true,
                            );
                        }
                    }
                });
            });
            ui.add_space(6.0);
        });

        // Bottom status feedback
        egui::TopBottomPanel::bottom("bottom_bar").show(ctx, |ui| {
            ui.add_space(5.0);
            let color = if self.status_is_error {
                egui::Color32::from_rgb(220, 60, 60)
            } else {
                egui::Color32::from_rgb(70, 150, 90)
            };
            ui.label(egui::RichText::new(&self.status_message).color(color));
            ui.add_space(5.0);
        });

        // Left sidebar: click an account to switch directly!
        egui::SidePanel::left("accounts_panel")
            .resizable(true)
            .default_width(230.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.heading("账号");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("+ 添加账号").clicked() {
                            self.form = AccountForm::new_blank();
                        }
                    });
                });
                ui.small("点击账号即可自动切换");
                ui.separator();

                let accounts = self.store.list_accounts().to_vec();
                let active_id = self.store.config().active_account_id.clone();

                let mut switch_req: Option<String> = None;
                let mut edit_req: Option<AccountProfile> = None;
                let mut delete_req: Option<String> = None;

                egui::ScrollArea::vertical().show(ui, |ui| {
                    if accounts.is_empty() {
                        ui.label("暂无账号，请在右侧登录。");
                    }
                    for acc in &accounts {
                        let is_active = active_id.as_deref() == Some(&acc.id);
                        ui.group(|ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let title = if is_active {
                                    format!("● {}", acc.display_name())
                                } else {
                                    acc.display_name().to_string()
                                };
                                // Clicking account name switches directly if not already active
                                if ui
                                    .add_enabled(
                                        !self.busy,
                                        egui::Button::new(title).selected(is_active),
                                    )
                                    .clicked()
                                {
                                    if !is_active {
                                        switch_req = Some(acc.id.clone());
                                    } else {
                                        edit_req = Some(acc.clone());
                                    }
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("×").on_hover_text("删除账号").clicked() {
                                            delete_req = Some(acc.id.clone());
                                        }
                                        if ui.small_button("编辑").clicked() {
                                            edit_req = Some(acc.clone());
                                        }
                                    },
                                );
                            });
                            let sub = if acc.anonymous {
                                format!("匿名 @ {}", acc.server_url)
                            } else {
                                format!("{} @ {}", acc.username, acc.server_url)
                            };
                            ui.small(sub);
                        });
                        ui.add_space(4.0);
                    }
                });

                if let Some(id) = switch_req {
                    self.switch_to_account(&id);
                }
                if let Some(profile) = edit_req {
                    let pwd = self.store.get_password(&profile.id).ok().flatten();
                    self.form = AccountForm::from_profile(&profile, pwd);
                }
                if let Some(id) = delete_req {
                    match self.store.remove_account(&id) {
                        Ok(removed) => {
                            if self.form.editing_id.as_deref() == Some(&removed.id) {
                                self.form = AccountForm::new_blank();
                            }
                            if self.store.list_accounts().is_empty() {
                                let mp = platform::resolve_mount_point(
                                    &self.store.config().mount_point,
                                    removed.drive_label(),
                                );
                                let _ = platform::uninstall_file_manager_integration(Some(&mp));
                                self.unmount();
                                if self.using_background_service {
                                    let _ = service::stop_user_service();
                                    self.using_background_service = false;
                                }
                            }
                            self.set_status(format!("已删除账号「{}」", removed.display_name()), false);
                            self.sync_tray();
                        }
                        Err(e) => self.set_status(format!("删除失败: {}", e), true),
                    }
                }
            });

        // Main panel: ultra-simple login/edit form + collapsed advanced settings
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            let title = if self.form.editing_id.is_some() {
                "账号设置"
            } else {
                "登录新账号"
            };
            ui.heading(title);
            ui.separator();

            let mut enter_pressed = false;
            egui::Grid::new("account_form_grid")
                .num_columns(2)
                .spacing([12.0, 12.0])
                .show(ui, |ui| {
                    ui.label("用户名：");
                    let r1 = ui.add(
                        egui::TextEdit::singleline(&mut self.form.username)
                            .hint_text("输入用户名（留空为匿名）")
                            .desired_width(280.0),
                    );
                    if r1.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        enter_pressed = true;
                    }
                    ui.end_row();

                    ui.label("密码：");
                    ui.horizontal(|ui| {
                        let r2 = ui.add(
                            egui::TextEdit::singleline(&mut self.form.password)
                                .password(!self.form.show_password)
                                .hint_text("输入密码")
                                .desired_width(220.0),
                        );
                        if r2.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            enter_pressed = true;
                        }
                        ui.checkbox(&mut self.form.show_password, "显示");
                    });
                    ui.end_row();

                    ui.label("服务地址：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.form.server_url)
                            .hint_text(DEFAULT_SERVER_URL)
                            .desired_width(280.0),
                    );
                    ui.end_row();

                    ui.label("备注名称：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.form.name)
                            .hint_text("可选，填写后驱动器将显示此名称")
                            .desired_width(280.0),
                    );
                    ui.end_row();
                });

            ui.add_space(16.0);
            ui.horizontal(|ui| {
                let btn_text = if self.busy {
                    "正在连接..."
                } else {
                    "连接并使用"
                };
                if ui
                    .add_enabled(
                        !self.busy,
                        egui::Button::new(egui::RichText::new(btn_text).size(15.0))
                            .min_size(egui::vec2(140.0, 34.0)),
                    )
                    .clicked()
                    || enter_pressed
                {
                    self.submit_form();
                }
                if self.busy {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("取消").size(14.0))
                                .min_size(egui::vec2(72.0, 34.0)),
                        )
                        .clicked()
                    {
                        self.cancel_busy("已取消连接", false);
                    }
                }
            });

            {
                ui.add_space(12.0);
                let mut autostart = service::is_service_installed();
                if ui
                    .checkbox(
                        &mut autostart,
                        "开机自动连接（关闭本窗口后网盘仍保持可用）",
                    )
                    .changed()
                {
                    if autostart {
                        self.unmount();
                        match service::install_user_service() {
                            Ok(_) => {
                                self.using_background_service = true;
                                self.set_status(
                                    format!(
                                        "已开启开机自动连接！以后打开 {} 直接用，关掉此窗口也不会断开。",
                                        platform::file_manager_name()
                                    ),
                                    false,
                                );
                            }
                            Err(e) => self.set_status(format!("开启失败: {}", e), true),
                        }
                    } else {
                        match service::uninstall_user_service() {
                            Ok(()) => {
                                self.using_background_service = false;
                                self.set_status("已关闭开机自动连接", false);
                            }
                            Err(e) => self.set_status(format!("关闭失败: {}", e), true),
                        }
                    }
                }
            }

            ui.add_space(16.0);
            egui::CollapsingHeader::new("高级设置")
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label("挂载入口路径：");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.mount_point_input)
                                .desired_width(220.0),
                        );
                        if ui.button("修改").clicked() {
                            let new_path = PathBuf::from(self.mount_point_input.trim());
                            if let Err(e) = self.store.set_mount_point(new_path.clone()) {
                                self.set_status(format!("修改失败: {}", e), true);
                            } else {
                                let label = self
                                    .store
                                    .active_account()
                                    .map(|a| a.drive_label().to_string())
                                    .unwrap_or_else(|| "Local Drive".to_string());
                                self.ensure_file_manager_integrated(&label);
                                if !self.using_background_service && self.is_mounted() {
                                    self.unmount();
                                    if let Some(active) = self.store.active_account().cloned() {
                                        self.verify_and_activate_profile(active);
                                    }
                                }
                                self.set_status(format!("挂载路径已更新为 {:?}", new_path), false);
                            }
                        }
                    });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("手动刷新目录").clicked() {
                            let name = self
                                .store
                                .active_account()
                                .map(|a| a.name.clone())
                                .unwrap_or_else(|| "当前账号".to_string());
                            self.spawn_background_refresh(name);
                        }
                        if self.using_background_service {
                            if ui.button("停止后台服务").clicked() {
                                match service::stop_user_service() {
                                    Ok(()) => {
                                        self.using_background_service = false;
                                        self.set_status("已停止后台服务并卸载网盘", false);
                                    }
                                    Err(e) => self.set_status(format!("停止服务失败: {}", e), true),
                                }
                            }
                        } else if self.is_mounted() {
                            if ui.button("停止挂载").clicked() {
                                self.unmount();
                            }
                        } else if service::is_service_installed() {
                            if ui.button("启动后台服务").clicked() {
                                match service::start_user_service() {
                                    Ok(()) => {
                                        self.using_background_service = true;
                                        self.set_status("已重新启动后台服务", false);
                                    }
                                    Err(e) => self.set_status(format!("启动服务失败: {}", e), true),
                                }
                            }
                        }
                    });

                    ui.add_space(6.0);
                    let log_dir = crate::logging::default_log_dir();
                    ui.horizontal_wrapped(|ui| {
                        ui.label("日志目录：");
                        if ui
                            .link(log_dir.to_string_lossy().to_string())
                            .on_hover_text("点击在文件管理器中打开日志目录")
                            .clicked()
                        {
                            let _ = std::fs::create_dir_all(&log_dir);
                            if let Err(e) = platform::open_in_file_manager(&log_dir) {
                                self.set_status(format!("打开日志目录失败: {}", e), true);
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.small_button("打开日志目录").clicked() {
                            let _ = std::fs::create_dir_all(&log_dir);
                            if let Err(e) = platform::open_in_file_manager(&log_dir) {
                                self.set_status(format!("打开日志目录失败: {}", e), true);
                            }
                        }
                        let preview_label = if self.show_log_preview {
                            "收起日志预览"
                        } else {
                            "预览最近日志"
                        };
                        if ui.small_button(preview_label).clicked() {
                            self.show_log_preview = !self.show_log_preview;
                            if self.show_log_preview {
                                self.log_preview_text = crate::logging::read_recent_logs(80);
                            }
                        }
                        if self.show_log_preview && ui.small_button("刷新日志").clicked() {
                            self.log_preview_text = crate::logging::read_recent_logs(80);
                        }
                    });
                    if self.show_log_preview {
                        ui.add_space(4.0);
                        egui::ScrollArea::vertical()
                            .id_salt("log_preview_scroll")
                            .max_height(150.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.log_preview_text)
                                        .font(egui::TextStyle::Monospace)
                                        .desired_width(f32::INFINITY)
                                        .interactive(false),
                                );
                            });
                    }

                    ui.add_space(8.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if !self.confirm_uninstall {
                            if ui
                                .button(
                                    egui::RichText::new("彻底卸载本程序")
                                        .color(egui::Color32::from_rgb(220, 70, 70)),
                                )
                                .clicked()
                            {
                                self.confirm_uninstall = true;
                            }
                        } else {
                            ui.label("将停止服务、卸载网盘并移除所有集成与已保存账号，确认？");
                            if ui
                                .button(
                                    egui::RichText::new("确认彻底卸载")
                                        .color(egui::Color32::from_rgb(230, 50, 50))
                                        .strong(),
                                )
                                .clicked()
                            {
                                self.unmount();
                                match service::uninstall_everything(true) {
                                    Ok(()) => {
                                        self.using_background_service = false;
                                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                    }
                                    Err(e) => {
                                        self.confirm_uninstall = false;
                                        self.set_status(format!("卸载失败: {}", e), true);
                                    }
                                }
                            }
                            if ui.button("取消").clicked() {
                                self.confirm_uninstall = false;
                            }
                        }
                    });
                });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.using_background_service {
            info!("应用退出，正在安全卸载挂载点");
            self.unmount();
            // If autostart background service is enabled and an account exists, hand off mount to it
            if service::is_service_installed() && self.store.active_account().is_some() {
                info!("已开启开机自动连接，交由后台服务接管挂载");
                let _ = service::start_user_service();
            }
        }
    }
}

fn configure_cjk_fonts(ctx: &egui::Context) {
    #[cfg(target_os = "linux")]
    let candidates = [
        "/usr/share/fonts/adobe-source-han-sans/SourceHanSansCN-Regular.otf",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/droid/DroidSansFallbackFull.ttf",
    ];
    #[cfg(target_os = "macos")]
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
    ];
    #[cfg(target_os = "windows")]
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk_font".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk_font".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk_font".to_owned());
            ctx.set_fonts(fonts);
            info!("已加载中文字体: {}", path);
            return;
        }
    }
}

fn load_app_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../../../packaging/assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

pub fn run_gui() -> anyhow::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([760.0, 460.0])
        .with_min_inner_size([640.0, 400.0])
        .with_title("Local Drive");
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "local-drive",
        options,
        Box::new(|cc| Ok(Box::new(DufsDesktopApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("启动 GUI 失败: {}", e))
}
