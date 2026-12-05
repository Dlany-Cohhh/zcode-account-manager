//! 统一错误类型。对外（前端/CLI）用 `Display` 中文消息。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZsError {
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("JSON 解析错误：{0}")]
    Json(#[from] serde_json::Error),

    #[error("凭据解密失败：{0}")]
    Decrypt(String),

    #[error("凭据钥匙串不可用：{0}")]
    Keyring(String),

    #[error("Token 无效（HTTP {0}），请重新登录")]
    TokenInvalid(u16),

    #[error("网络请求失败：{0}")]
    Network(String),

    #[error("服务端限流，退避重试后仍失败")]
    RateLimited,

    #[error("网关错误：{0}")]
    Gateway(String),

    /// 网关 SQLite 库读取失败（结构漂移/被占用）；只读展示用，不阻断主流程
    #[error("网关数据库读取失败：{0}")]
    GatewayDb(String),

    /// 网关控制台会话过期/未登录（命令层捕获后重新登录重试）
    #[error("网关会话过期，请重新登录")]
    GatewayUnauthorized,

    /// /v1 Bearer 网关密钥被拒（无效/已删除/无权限）。与管理控制台会话过期区分，避免误导用户去重新登录。
    #[error("网关密钥无效：{0}。请在控制台「密钥」页确认，并更新「设置 → API 网关」的密钥")]
    GatewayKeyInvalid(String),

    #[error("切换已禁用（ZCODE_SWITCH_DISABLE_SWITCH=1）")]
    SwitchDisabled,

    #[error("{0}")]
    Message(String),
}

impl ZsError {
    pub fn msg(message: impl Into<String>) -> Self {
        ZsError::Message(message.into())
    }
}

pub type Result<T> = std::result::Result<T, ZsError>;
