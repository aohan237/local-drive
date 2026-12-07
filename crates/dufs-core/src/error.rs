use thiserror::Error;

#[derive(Debug, Error)]
pub enum DufsError {
    #[error("认证失败（用户名或密码错误）")]
    Unauthorized,

    #[error("没有权限执行该操作: {0}")]
    Forbidden(String),

    #[error("路径不存在: {0}")]
    NotFound(String),

    #[error("路径冲突或已存在: {0}")]
    Conflict(String),

    #[error("服务端不支持该操作: {0}")]
    MethodNotAllowed(String),

    #[error("HTTP 状态错误 {status}: {message}")]
    HttpStatus { status: u16, message: String },

    #[error("网络请求失败: {0}")]
    Network(#[from] reqwest::Error),

    #[error("服务暂时不可达（已触发快速失败保护，稍后自动重试）: {0}")]
    Unavailable(String),

    #[error("WebDAV XML 解析失败: {0}")]
    XmlParse(String),

    #[error("配置错误: {0}")]
    Config(String),

    #[error("凭据存储错误: {0}")]
    Keyring(String),

    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
}
