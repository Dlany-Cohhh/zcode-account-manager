//! zcode-switch 核心：账号快照、额度、热切换、网关集成。
//! 分层约束见 zcode-switch-framework.md：本 crate 不依赖 tauri，可独立 CLI 使用。

pub mod activity;
pub mod autologin;
pub mod autostart;
pub mod backup;
pub mod claim;
pub mod crypto;
pub mod diag;
pub mod error;
pub mod fingerprint;
pub mod gateway;
pub mod gatewaydb;
pub mod gatewayimport;
pub mod paths;
pub mod predict;
pub mod procutil;
pub mod quota;
pub mod risk;
pub mod session;
pub mod settings;
pub mod shellopen;
pub mod store;
pub mod switcher;
pub mod trayicon;

#[cfg(test)]
pub mod testutil;

pub use error::{Result, ZsError};
pub use fingerprint::Fingerprint;
pub use paths::Paths;
pub use quota::{BillingClient, PlanInfo, QuotaInfo, QuotaItem};
pub use settings::Settings;
pub use store::{Account, Store};
