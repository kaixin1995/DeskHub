use chrono::Utc;
use deskhub_domain::format_db_uuid;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SqliteConnectionFactory, StorageError};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEventRecord {
    pub id: String,
    pub at: String,
    pub action: String,
    pub target_id: Option<String>,
    pub result: String,
    pub details_json: Option<String>,
}

const SENSITIVE_MARKERS: &[&str] = &[
    "password",
    "passphrase",
    "secret",
    "api_key",
    "apikey",
    "access_key",
    "accesskey",
    "access_token",
    "accesstoken",
    "token",
    "authorization",
    "bearer ",
    "private key",
    "-----begin",
    "sk-",
    "kuku-relay://",
];

/// 红线 #6：审计日志内置敏感信息二次兜底过滤，失败静默绝不阻断业务。
pub struct SqliteAuditLog {
    factory: SqliteConnectionFactory,
}

impl SqliteAuditLog {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn record(&self, action: &str, target_id: Option<&str>, result: &str, details_json: Option<&str>) {
        let safe_target = target_id.filter(|t| !contains_sensitive(t));
        let safe_result = if contains_sensitive(result) { "[REDACTED]" } else { result };
        let safe_details = details_json.filter(|d| !contains_sensitive(d));
        let Ok(conn) = self.factory.open() else { return };
        let _ = conn.execute(
            "INSERT INTO AuditEvents(Id, At, Action, TargetId, Result, DetailsJson) VALUES(?1,?2,?3,?4,?5,?6);",
            params![
                format_db_uuid(&Uuid::new_v4()),
                Utc::now().to_rfc3339(),
                action,
                safe_target,
                safe_result,
                safe_details
            ],
        );
    }

    pub fn list_recent(&self, limit: usize) -> Result<Vec<AuditEventRecord>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Id, At, Action, TargetId, Result, DetailsJson FROM AuditEvents ORDER BY At DESC LIMIT ?1;",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(AuditEventRecord {
                id: r.get(0)?,
                at: r.get(1)?,
                action: r.get(2)?,
                target_id: r.get(3)?,
                result: r.get(4)?,
                details_json: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }
}

fn contains_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    SENSITIVE_MARKERS.iter().any(|m| lower.contains(m))
}
