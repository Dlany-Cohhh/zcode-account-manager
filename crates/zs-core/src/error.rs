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
