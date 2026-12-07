use crate::gui::AppAction;
use dufs_core::AccountProfile;
use ksni::menu::{CheckmarkItem, StandardItem, SubMenu};
use ksni::{MenuItem, ToolTip, Tray, TrayService};
use std::sync::mpsc::Sender;

#[derive(Debug, Clone)]
pub struct TraySnapshot {
    pub mounted: bool,
    pub active_account_id: Option<String>,
    pub status_line: String,
    pub accounts: Vec<AccountProfile>,
}

pub struct DufsTray {
    pub snapshot: TraySnapshot,
    pub tx: Sender<AppAction>,
}

impl Tray for DufsTray {
    fn id(&self) -> String {
        "local-drive".to_string()
    }

    fn title(&self) -> String {
        "Local Drive".to_string()
    }

    fn icon_name(&self) -> String {
        if self.snapshot.mounted {
            "folder-remote".to_string()
        } else {
            "network-offline".to_string()
        }
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: self.icon_name(),
            title: "Local Drive".to_string(),
            description: self.snapshot.status_line.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send(AppAction::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();

        items.push(
            StandardItem {
                label: self.snapshot.status_line.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
        );

        items.push(MenuItem::Separator);

        items.push(
            StandardItem {
                label: "在 Dolphin 中打开".to_string(),
                icon_name: "system-file-manager".to_string(),
                enabled: self.snapshot.mounted,
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send(AppAction::OpenDolphin);
                }),
                ..Default::default()
            }
            .into(),
        );

        items.push(
            StandardItem {
                label: "刷新目录缓存".to_string(),
                icon_name: "view-refresh".to_string(),
                enabled: self.snapshot.mounted,
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send(AppAction::Refresh);
                }),
                ..Default::default()
            }
            .into(),
        );

        // Account switching submenu
        let account_items: Vec<MenuItem<Self>> = if self.snapshot.accounts.is_empty() {
            vec![StandardItem {
                label: "（暂无已保存账号）".to_string(),
                enabled: false,
                ..Default::default()
            }
            .into()]
        } else {
            self.snapshot
                .accounts
                .iter()
                .map(|acc| {
                    let is_active = self.snapshot.active_account_id.as_deref() == Some(&acc.id);
                    let id = acc.id.clone();
                    let label = if acc.anonymous {
                        format!("{} (匿名)", acc.display_name())
                    } else {
                        format!("{} ({})", acc.display_name(), acc.username)
                    };
                    CheckmarkItem {
                        label,
                        checked: is_active,
                        activate: Box::new(move |tray: &mut Self| {
                            let _ = tray.tx.send(AppAction::SwitchAccount(id.clone()));
                        }),
                        ..Default::default()
                    }
                    .into()
                })
                .collect()
        };

        items.push(
            SubMenu {
                label: "切换账号".to_string(),
                icon_name: "user-identity".to_string(),
                submenu: account_items,
                ..Default::default()
            }
            .into(),
        );

        items.push(MenuItem::Separator);

        items.push(
            StandardItem {
                label: "账号管理窗口".to_string(),
                icon_name: "preferences-system-users".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send(AppAction::ShowWindow);
                }),
                ..Default::default()
            }
            .into(),
        );

        let mount_label = if self.snapshot.mounted {
            "断开挂载".to_string()
        } else {
            "立即挂载".to_string()
        };
        items.push(
            StandardItem {
                label: mount_label,
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send(AppAction::ToggleMount);
                }),
                ..Default::default()
            }
            .into(),
        );

        items.push(MenuItem::Separator);

        items.push(
            StandardItem {
                label: "退出".to_string(),
                icon_name: "application-exit".to_string(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.tx.send(AppAction::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}

pub fn start_tray(snapshot: TraySnapshot, tx: Sender<AppAction>) -> ksni::Handle<DufsTray> {
    let service = TrayService::new(DufsTray { snapshot, tx });
    let handle = service.handle();
    service.spawn();
    handle
}
