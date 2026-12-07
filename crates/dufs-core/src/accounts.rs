use crate::client::DufsClient;
use crate::error::DufsError;
use crate::DEFAULT_SERVER_URL;
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use uuid::Uuid;

const KEYRING_SERVICE: &str = "local-drive";

/// Extensible backend protocol type for future multi-service support (dufs, WebDAV, SFTP, S3, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    #[default]
    DufsWebDav,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub backend: BackendKind,
    pub server_url: String,
    pub username: String,
    #[serde(default)]
    pub anonymous: bool,
}

impl AccountProfile {
    /// Display name for UI account list (falls back to username if no remark was entered).
    pub fn display_name(&self) -> &str {
        if !self.name.trim().is_empty() {
            self.name.trim()
        } else if !self.username.trim().is_empty() {
            self.username.trim()
        } else {
            "默认账号"
        }
    }

    /// Drive label shown in Explorer / Dolphin (uses remark if provided, otherwise default "Local Drive").
    pub fn drive_label(&self) -> &str {
        if !self.name.trim().is_empty() {
            self.name.trim()
        } else {
            "Local Drive"
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub active_account_id: Option<String>,
    pub mount_point: PathBuf,
    #[serde(default = "default_true")]
    pub auto_mount: bool,
    #[serde(default)]
    pub accounts: Vec<AccountProfile>,
}

fn default_true() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            active_account_id: None,
            mount_point: default_mount_point(),
            auto_mount: true,
            accounts: Vec::new(),
        }
    }
}

pub fn default_mount_point() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        PathBuf::from("Z:")
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(user_dirs) = UserDirs::new() {
            user_dirs.home_dir().join("LocalDrive")
        } else {
            PathBuf::from("/tmp/LocalDrive")
        }
    }
}

pub fn config_dir() -> Result<PathBuf, DufsError> {
    let proj = ProjectDirs::from("io", "local-drive", "local-drive")
        .ok_or_else(|| DufsError::Config("无法获取用户配置目录".to_string()))?;
    let dir = proj.config_dir().to_path_buf();
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub struct AccountStore {
    config_path: PathBuf,
    fallback_secrets_path: PathBuf,
    config: AppConfig,
}

impl AccountStore {
    pub fn load() -> Result<Self, DufsError> {
        let dir = config_dir()?;
        Self::load_from_dir(&dir)
    }

    pub fn load_from_dir(dir: &Path) -> Result<Self, DufsError> {
        fs::create_dir_all(dir)?;
        let config_path = dir.join("config.json");
        let fallback_secrets_path = dir.join("secrets.json");

        let config = if config_path.exists() {
            let content = fs::read_to_string(&config_path)?;
            serde_json::from_str::<AppConfig>(&content)
                .map_err(|e| DufsError::Config(format!("配置文件解析失败: {}", e)))?
        } else {
            AppConfig::default()
        };

        Ok(Self {
            config_path,
            fallback_secrets_path,
            config,
        })
    }

    pub fn save(&self) -> Result<(), DufsError> {
        let json = serde_json::to_string_pretty(&self.config)
            .map_err(|e| DufsError::Config(e.to_string()))?;
        fs::write(&self.config_path, json)?;
        Ok(())
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut AppConfig {
        &mut self.config
    }

    pub fn set_mount_point(&mut self, path: PathBuf) -> Result<(), DufsError> {
        self.config.mount_point = path;
        self.save()
    }

    pub fn list_accounts(&self) -> &[AccountProfile] {
        &self.config.accounts
    }

    pub fn active_account(&self) -> Option<&AccountProfile> {
        let id = self.config.active_account_id.as_deref()?;
        self.config.accounts.iter().find(|a| a.id == id)
    }

    pub fn find_by_name_or_id(&self, key: &str) -> Option<&AccountProfile> {
        self.config
            .accounts
            .iter()
            .find(|a| a.id == key || a.name.eq_ignore_ascii_case(key))
    }

    pub fn add_account(
        &mut self,
        name: String,
        server_url: String,
        username: String,
        password: Option<String>,
        set_active: bool,
    ) -> Result<AccountProfile, DufsError> {
        let url = if server_url.trim().is_empty() {
            DEFAULT_SERVER_URL.to_string()
        } else {
            server_url.trim().trim_end_matches('/').to_string()
        };

        let anonymous = username.trim().is_empty();
        let profile = AccountProfile {
            id: Uuid::new_v4().to_string(),
            name: name.trim().to_string(),
            backend: BackendKind::DufsWebDav,
            server_url: url,
            username: username.trim().to_string(),
            anonymous,
        };

        if !anonymous {
            if let Some(pwd) = password {
                self.store_password(&profile.id, &pwd)?;
            }
        }

        if set_active || self.config.active_account_id.is_none() {
            self.config.active_account_id = Some(profile.id.clone());
        }
        self.config.accounts.push(profile.clone());
        self.save()?;
        Ok(profile)
    }

    pub fn update_account(
        &mut self,
        id: &str,
        name: String,
        server_url: String,
        username: String,
        new_password: Option<String>,
    ) -> Result<AccountProfile, DufsError> {
        let url = if server_url.trim().is_empty() {
            DEFAULT_SERVER_URL.to_string()
        } else {
            server_url.trim().trim_end_matches('/').to_string()
        };
        let anonymous = username.trim().is_empty();

        let updated = {
            let acc = self
                .config
                .accounts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or_else(|| DufsError::NotFound(format!("账号 {}", id)))?;
            acc.name = name.trim().to_string();
            acc.server_url = url;
            acc.username = username.trim().to_string();
            acc.anonymous = anonymous;
            acc.clone()
        };

        if anonymous {
            let _ = self.delete_password(id);
        } else if let Some(pwd) = new_password {
            if !pwd.is_empty() {
                self.store_password(id, &pwd)?;
            }
        }

        self.save()?;
        Ok(updated)
    }

    pub fn remove_account(&mut self, key: &str) -> Result<AccountProfile, DufsError> {
        let idx = self
            .config
            .accounts
            .iter()
            .position(|a| a.id == key || a.name.eq_ignore_ascii_case(key))
            .ok_or_else(|| DufsError::NotFound(format!("账号 '{}'", key)))?;

        let removed = self.config.accounts.remove(idx);
        let _ = self.delete_password(&removed.id);

        if self.config.active_account_id.as_deref() == Some(&removed.id) {
            self.config.active_account_id = self.config.accounts.first().map(|a| a.id.clone());
        }
        self.save()?;
        Ok(removed)
    }

    pub fn switch_active(&mut self, key: &str) -> Result<AccountProfile, DufsError> {
        let found = self
            .find_by_name_or_id(key)
            .cloned()
            .ok_or_else(|| DufsError::NotFound(format!("账号 '{}'", key)))?;
        self.config.active_account_id = Some(found.id.clone());
        self.save()?;
        Ok(found)
    }

    pub fn build_client(&self, profile: &AccountProfile) -> Result<DufsClient, DufsError> {
        if profile.anonymous {
            DufsClient::new(&profile.server_url, None, None)
        } else {
            let pwd = self.get_password(&profile.id)?;
            DufsClient::new(
                &profile.server_url,
                Some(profile.username.clone()),
                pwd,
            )
        }
    }

    pub fn build_active_client(&self) -> Result<(AccountProfile, DufsClient), DufsError> {
        let profile = self
            .active_account()
            .cloned()
            .ok_or_else(|| DufsError::Config("尚未配置任何账号，请先添加账号".to_string()))?;
        let client = self.build_client(&profile)?;
        Ok((profile, client))
    }

    pub fn store_password(&self, account_id: &str, password: &str) -> Result<(), DufsError> {
        match keyring::Entry::new(KEYRING_SERVICE, account_id)
            .and_then(|entry| entry.set_password(password))
        {
            Ok(()) => {
                info!("已将账号 {} 的密码保存至系统密钥库", account_id);
                // Clean up any stale fallback entry
                let _ = self.delete_fallback_password(account_id);
                Ok(())
            }
            Err(e) => {
                warn!(
                    "系统密钥库不可用 ({})，回退至受限权限本地文件 {:?}",
                    e, self.fallback_secrets_path
                );
                self.store_fallback_password(account_id, password)
            }
        }
    }

    pub fn get_password(&self, account_id: &str) -> Result<Option<String>, DufsError> {
        match keyring::Entry::new(KEYRING_SERVICE, account_id)
            .and_then(|entry| entry.get_password())
        {
            Ok(pwd) => Ok(Some(pwd)),
            Err(keyring::Error::NoEntry) => self.get_fallback_password(account_id),
            Err(e) => {
                warn!("读取系统密钥库失败 ({})，尝试读取本地回退文件", e);
                self.get_fallback_password(account_id)
            }
        }
    }

    pub fn delete_password(&self, account_id: &str) -> Result<(), DufsError> {
        if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, account_id) {
            let _ = entry.delete_credential();
        }
        let _ = self.delete_fallback_password(account_id);
        Ok(())
    }

    fn load_fallback_map(&self) -> Result<HashMap<String, String>, DufsError> {
        if !self.fallback_secrets_path.exists() {
            return Ok(HashMap::new());
        }
        let content = fs::read_to_string(&self.fallback_secrets_path)?;
        let map = serde_json::from_str(&content).unwrap_or_default();
        Ok(map)
    }

    fn save_fallback_map(&self, map: &HashMap<String, String>) -> Result<(), DufsError> {
        let json = serde_json::to_string_pretty(map)
            .map_err(|e| DufsError::Keyring(e.to_string()))?;
        fs::write(&self.fallback_secrets_path, json)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = fs::Permissions::from_mode(0o600);
            let _ = fs::set_permissions(&self.fallback_secrets_path, perms);
        }
        Ok(())
    }

    fn store_fallback_password(&self, account_id: &str, password: &str) -> Result<(), DufsError> {
        let mut map = self.load_fallback_map()?;
        map.insert(account_id.to_string(), password.to_string());
        self.save_fallback_map(&map)
    }

    fn get_fallback_password(&self, account_id: &str) -> Result<Option<String>, DufsError> {
        let map = self.load_fallback_map()?;
        Ok(map.get(account_id).cloned())
    }

    fn delete_fallback_password(&self, account_id: &str) -> Result<(), DufsError> {
        let mut map = self.load_fallback_map()?;
        if map.remove(account_id).is_some() {
            self.save_fallback_map(&map)?;
        }
        Ok(())
    }
}
