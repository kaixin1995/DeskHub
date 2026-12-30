use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 服务器操作系统类型（Migration003 起；老数据默认 0=Windows）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(i32)]
pub enum OsType {
    #[default]
    Windows = 0,
    Linux = 1,
}

impl OsType {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Linux,
            _ => Self::Windows,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Windows => crate::DEFAULT_RDP_PORT,
            Self::Linux => crate::DEFAULT_SSH_PORT,
        }
    }
}

/// 连接协议（P1 起与 OsType 解耦；老库按 OsType 自动推演，Schema v5 起持久化至 Servers.Protocol）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(i32)]
pub enum ConnectionProtocol {
    #[default]
    Auto = 0,
    Rdp = 1,
    Ssh = 2,
    Krp = 3,
}

impl ConnectionProtocol {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::Rdp,
            2 => Self::Ssh,
            3 => Self::Krp,
            _ => Self::Auto,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// 当为 Auto 时按 OsType 推演实际协议（Windows→RDP, Linux→SSH）。
    pub fn resolve(self, os: OsType) -> Self {
        match self {
            Self::Auto => match os {
                OsType::Windows => Self::Rdp,
                OsType::Linux => Self::Ssh,
            },
            explicit => explicit,
        }
    }
}

/// 自建 KuKu 中继节点（Schema v5 `SelfHostedRelays` 表；Access Key 存 CredentialVault 加密槽不落明文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfHostedRelay {
    pub id: Uuid,
    pub name: String,
    pub ws_url: String,
    pub server_pubkey_hex: Option<String>,
    pub connection_mode: String,
    pub has_access_key: bool,
}

/// KuKu Remote (KRP) Ed25519 主机指纹表（Schema v5 `KrpKnownHosts`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KrpKnownHost {
    pub host_id: String,
    pub name: String,
    pub fingerprint: String,
    pub pubkey_hex: String,
    pub first_trusted_at: DateTime<Utc>,
}

/// SSH 认证方式（Migration004 起；默认 0=密码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(i32)]
pub enum SshAuthType {
    #[default]
    Password = 0,
    PrivateKey = 1,
}

impl SshAuthType {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::PrivateKey,
            _ => Self::Password,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerGroup {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub sort_order: i32,
    pub settings_json: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettings {
    #[serde(alias = "CredentialProfileId")]
    pub credential_profile_id: Option<Uuid>,
}

impl GroupSettings {
    pub fn parse(json: Option<&str>) -> Self {
        let Some(s) = json.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::default();
        };
        serde_json::from_str(s).unwrap_or_default()
    }

    pub fn serialize(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    pub id: Uuid,
    pub group_id: Uuid,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub os_type: OsType,
    /// 连接协议（与 OsType 解耦；老库缺列时默认 Auto 按 OsType 推演，Schema v5 起持久化）。
    #[serde(default)]
    pub protocol: ConnectionProtocol,
    pub notes: Option<String>,
    pub tags_json: Option<String>,
    pub credential_profile_id: Option<Uuid>,
    pub gateway_profile_id: Option<Uuid>,
    pub settings_json: Option<String>,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Server {
    pub fn effective_protocol(&self) -> ConnectionProtocol {
        self.protocol.resolve(self.os_type)
    }

    pub fn parsed_tags(&self) -> Vec<String> {
        let Some(raw) = self.tags_json.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialProfile {
    pub id: Uuid,
    pub name: String,
    pub username: String,
    pub domain: Option<String>,
    pub auth_type: SshAuthType,
    pub key_path: Option<String>,
    pub has_password: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayProfile {
    pub id: Uuid,
    pub name: String,
    pub hostname: String,
    pub port: u16,
    pub credential_profile_id: Option<Uuid>,
    pub settings_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshKnownHost {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub key_type_name: String,
    pub first_trusted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VaultStatus {
    NotInitialized,
    Locked,
    Unlocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteSessionState {
    Idle,
    Connecting,
    Connected,
    Disconnecting,
    Disconnected,
    #[serde(rename = "Reconnecting", alias = "ReconnectWaiting", alias = "reconnectWaiting")]
    ReconnectWaiting,
    Failed,
}
