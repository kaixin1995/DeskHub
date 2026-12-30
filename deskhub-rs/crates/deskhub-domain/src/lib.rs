pub mod disconnect;
pub mod entities;
pub mod error;
pub mod reconnect;
pub mod settings;
pub mod smart_group;

pub use disconnect::*;
pub use entities::*;
pub use error::*;
pub use reconnect::*;
pub use settings::*;
pub use smart_group::*;

/// 默认 RDP 端口。
pub const DEFAULT_RDP_PORT: u16 = 3389;
/// 默认 SSH 端口。
pub const DEFAULT_SSH_PORT: u16 = 22;
/// 默认 KuKu Remote (KRP) 直连端口（与上游 `kuku_proto::DEFAULT_KRP_PORT` 一致）。
pub const DEFAULT_KRP_PORT: u16 = 17582;
/// 默认 RD Gateway 端口。
pub const DEFAULT_GATEWAY_PORT: u16 = 443;

/// 将 UUID 格式化为与 Microsoft.Data.Sqlite 一致的大写带连字符字符串（红线 #7）。
#[inline]
pub fn format_db_uuid(id: &uuid::Uuid) -> String {
    id.hyphenated().to_string().to_ascii_uppercase()
}

/// 将 UUID 格式化为与 C# `Guid.ToString("N")` 一致的 32 位小写无连字符字符串（用于 AAD）。
#[inline]
pub fn format_aad_uuid(id: &uuid::Uuid) -> String {
    id.simple().to_string()
}

/// 解析数据库中的 UUID 文本（大小写不敏感）。
pub fn parse_db_uuid(raw: &str) -> Result<uuid::Uuid, DomainError> {
    uuid::Uuid::parse_str(raw.trim()).map_err(|_| DomainError::Validation(format!("无效的 UUID：{raw}")))
}
