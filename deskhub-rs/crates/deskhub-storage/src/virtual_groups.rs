use chrono::{DateTime, Utc};
use deskhub_domain::{format_db_uuid, parse_db_uuid};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SqliteConnectionFactory, StorageError};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentConnection {
    pub server_id: Uuid,
    pub last_connected_at: DateTime<Utc>,
    pub result_code: Option<i32>,
    pub connection_count: i32,
}

pub struct VirtualGroupRepository {
    factory: SqliteConnectionFactory,
}

impl VirtualGroupRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn list_favorites(&self) -> Result<Vec<Uuid>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare("SELECT ServerId FROM Favorites ORDER BY SortOrder;")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for item in rows {
            out.push(parse_db_uuid(&item?)?);
        }
        Ok(out)
    }

    pub fn set_favorite(&self, server_id: &Uuid, favorite: bool) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        let sid = format_db_uuid(server_id);
        if favorite {
            conn.execute(
                "INSERT OR IGNORE INTO Favorites(ServerId, SortOrder) VALUES(?1, 0);",
                [sid],
            )?;
        } else {
            conn.execute("DELETE FROM Favorites WHERE ServerId=?1 COLLATE NOCASE;", [sid])?;
        }
        Ok(())
    }

    pub fn record_connection(&self, server_id: &Uuid, result_code: Option<i32>) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        let sid = format_db_uuid(server_id);
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO RecentConnections(ServerId, LastConnectedAt, ResultCode, ConnectionCount) VALUES(?1, ?2, ?3, 1) ON CONFLICT(ServerId) DO UPDATE SET LastConnectedAt=excluded.LastConnectedAt, ResultCode=excluded.ResultCode, ConnectionCount=RecentConnections.ConnectionCount + 1;",
            params![sid, now, result_code],
        )?;
        Ok(())
    }

    pub fn list_recent(&self, limit: usize) -> Result<Vec<RecentConnection>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT ServerId, LastConnectedAt, ResultCode, ConnectionCount FROM RecentConnections ORDER BY LastConnectedAt DESC LIMIT ?1;",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i32>>(2)?,
                r.get::<_, i32>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (sid, dt, code, cnt) = item?;
            out.push(RecentConnection {
                server_id: parse_db_uuid(&sid)?,
                last_connected_at: DateTime::parse_from_rfc3339(&dt)
                    .map(|d| d.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now()),
                result_code: code,
                connection_count: cnt,
            });
        }
        Ok(out)
    }
}
