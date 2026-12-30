//! 每服务器 + 全局两级快捷命令与历史记录模型。

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickCommand {
    pub id: Uuid,
    /// `None` 表示全局快捷命令；`Some(server_id)` 表示特定服务器快捷命令。
    pub server_id: Option<Uuid>,
    pub name: String,
    pub command: String,
    pub auto_enter: bool,
    pub category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHistoryEntry {
    pub command: String,
    pub executed_at: String,
    pub server_id: Option<Uuid>,
}

pub fn default_global_quick_commands() -> Vec<QuickCommand> {
    vec![
        QuickCommand {
            id: Uuid::parse_str("00000000-0000-0000-0000-000000000101").unwrap(),
            server_id: None,
            name: "系统负载与内存".into(),
            command: "uptime && free -h && df -h".into(),
            auto_enter: true,
            category: Some("诊断".into()),
        },
        QuickCommand {
            id: Uuid::parse_str("00000000-0000-0000-0000-000000000102").unwrap(),
            server_id: None,
            name: "监听端口列表".into(),
            command: "ss -tulpn || netstat -tulpn".into(),
            auto_enter: true,
            category: Some("网络".into()),
        },
        QuickCommand {
            id: Uuid::parse_str("00000000-0000-0000-0000-000000000103").unwrap(),
            server_id: None,
            name: "Docker 容器状态".into(),
            command: "docker ps --format 'table {{.Names}}\\t{{.Status}}\\t{{.Ports}}'".into(),
            auto_enter: true,
            category: Some("容器".into()),
        },
        QuickCommand {
            id: Uuid::parse_str("00000000-0000-0000-0000-000000000104").unwrap(),
            server_id: None,
            name: "最近系统错误日志".into(),
            command: "journalctl -p err -n 50 --no-pager".into(),
            auto_enter: true,
            category: Some("日志".into()),
        },
    ]
}
