use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use deskhub_domain::{
    ConnectionProtocol, CredentialProfile, DomainError, GatewayProfile, GroupSettings,
    KrpKnownHost, OsType, SelfHostedRelay, Server, ServerGroup, SmartGroup, SshAuthType,
    SshKnownHost, format_db_uuid, parse_db_uuid,
};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::{SqliteConnectionFactory, StorageError};

pub const UNGROUPED_NAME: &str = "未分组";

pub struct ServerGroupRepository {
    factory: SqliteConnectionFactory,
}

impl ServerGroupRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<ServerGroup>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Id, ParentId, Name, SortOrder, SettingsJson, CreatedAt, UpdatedAt FROM [Groups] ORDER BY SortOrder, Name;",
        )?;
        let rows = stmt.query_map([], |r| {
            let id_s: String = r.get(0)?;
            let parent_s: Option<String> = r.get(1)?;
            let created_s: String = r.get(5)?;
            let updated_s: String = r.get(6)?;
            Ok((
                id_s,
                parent_s,
                r.get::<_, String>(2)?,
                r.get::<_, i32>(3)?,
                r.get::<_, Option<String>>(4)?,
                created_s,
                updated_s,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id_s, parent_s, name, sort_order, settings_json, created_s, updated_s) = item?;
            out.push(ServerGroup {
                id: parse_db_uuid(&id_s)?,
                parent_id: match parent_s {
                    Some(p) if !p.trim().is_empty() => Some(parse_db_uuid(&p)?),
                    _ => None,
                },
                name,
                sort_order,
                settings_json,
                created_at: parse_dt(&created_s),
                updated_at: parse_dt(&updated_s),
            });
        }
        Ok(out)
    }

    /// 红线 #3：确保「未分组」物理组存在，供删除根级分组时兜底承接子服务器，避免非空外键崩溃。
    pub fn ensure_ungrouped(&self) -> Result<Uuid, StorageError> {
        let conn = self.factory.open()?;
        let existing: Option<String> = conn
            .query_row(
                "SELECT Id FROM [Groups] WHERE ParentId IS NULL AND Name = ?1 LIMIT 1;",
                [UNGROUPED_NAME],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id_s) = existing {
            return Ok(parse_db_uuid(&id_s)?);
        }
        let id = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO [Groups](Id, ParentId, Name, SortOrder, SettingsJson, CreatedAt, UpdatedAt) VALUES(?1, NULL, ?2, 999999, NULL, ?3, ?3);",
            params![format_db_uuid(&id), UNGROUPED_NAME, now],
        )?;
        Ok(id)
    }

    pub fn add(&self, group: &ServerGroup) -> Result<(), StorageError> {
        if group.name.trim().is_empty() {
            return Err(DomainError::Validation("分组名称不能为空。".into()).into());
        }
        let conn = self.factory.open()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO [Groups](Id, ParentId, Name, SortOrder, SettingsJson, CreatedAt, UpdatedAt) VALUES(?1,?2,?3,?4,?5,?6,?6);",
            params![
                format_db_uuid(&group.id),
                group.parent_id.as_ref().map(format_db_uuid),
                group.name.trim(),
                group.sort_order,
                group.settings_json,
                now
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, group: &ServerGroup) -> Result<(), StorageError> {
        if group.name.trim().is_empty() {
            return Err(DomainError::Validation("分组名称不能为空。".into()).into());
        }
        if group.parent_id == Some(group.id) {
            return Err(DomainError::Validation("分组不能将自身设为父分组。".into()).into());
        }
        let mut conn = self.factory.open()?;
        let tx = conn.transaction()?;
        // 防多节点父子环（红线 #3：禁止 A -> B -> A 导致整棵子树消失）
        if let Some(mut cursor) = group.parent_id {
            let mut parent_map: HashMap<Uuid, Option<Uuid>> = HashMap::new();
            {
                let mut stmt = tx.prepare("SELECT Id, ParentId FROM [Groups];")?;
                let rows = stmt.query_map([], |r| {
                    let id_s: String = r.get(0)?;
                    let pid_s: Option<String> = r.get(1)?;
                    Ok((id_s, pid_s))
                })?;
                for row in rows {
                    let (id_s, pid_s) = row?;
                    if let Ok(id) = parse_db_uuid(&id_s) {
                        let pid = pid_s.as_deref().and_then(|s| parse_db_uuid(s).ok());
                        parent_map.insert(id, pid);
                    }
                }
            }
            let mut visited = HashSet::new();
            visited.insert(group.id);
            loop {
                if !visited.insert(cursor) {
                    return Err(DomainError::Validation("分组层级不能形成循环嵌套。".into()).into());
                }
                match parent_map.get(&cursor).copied().flatten() {
                    Some(next) => cursor = next,
                    None => break,
                }
            }
        }
        let changed = tx.execute(
            "UPDATE [Groups] SET ParentId=?1, Name=?2, SortOrder=?3, SettingsJson=?4, UpdatedAt=?5 WHERE Id=?6 COLLATE NOCASE;",
            params![
                group.parent_id.as_ref().map(format_db_uuid),
                group.name.trim(),
                group.sort_order,
                group.settings_json,
                Utc::now().to_rfc3339(),
                format_db_uuid(&group.id)
            ],
        )?;
        if changed != 1 {
            return Err(DomainError::NotFound("分组不存在或已被删除。".into()).into());
        }
        tx.commit()?;
        Ok(())
    }

    /// 红线 #3：删除分组时原子将子服务器迁往父组或「未分组」物理组，绝不触发外键非空崩溃。
    pub fn delete(&self, id: &Uuid) -> Result<(), StorageError> {
        let mut conn = self.factory.open()?;
        let id_str = format_db_uuid(id);
        let tx = conn.transaction()?;
        let existing: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT Id, ParentId FROM [Groups] WHERE Id = ?1 COLLATE NOCASE;",
                [&id_str],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((raw_id, parent_id)) = existing else {
            return Ok(());
        };

        let fallback_group_id = match parent_id {
            Some(ref p) if !p.trim().is_empty() => p.clone(),
            _ => {
                // 事务内直接查/建「未分组」，保留原始 Id 大小写兼容外键
                let ungrouped_raw: Option<String> = tx
                    .query_row(
                        "SELECT Id FROM [Groups] WHERE Name = ?1 AND ParentId IS NULL LIMIT 1;",
                        [UNGROUPED_NAME],
                        |r| r.get(0),
                    )
                    .optional()?;
                let raw_ungrouped = match ungrouped_raw {
                    Some(u) => u,
                    None => {
                        let new_id = format_db_uuid(&Uuid::new_v4());
                        let now = Utc::now().to_rfc3339();
                        tx.execute(
                            "INSERT INTO [Groups](Id, ParentId, Name, SortOrder, SettingsJson, CreatedAt, UpdatedAt) VALUES(?1, NULL, ?2, 999999, NULL, ?3, ?3);",
                            params![&new_id, UNGROUPED_NAME, now],
                        )?;
                        new_id
                    }
                };
                if raw_ungrouped.eq_ignore_ascii_case(&raw_id) {
                    return Err(DomainError::Validation("系统保留的「未分组」不能删除。".into()).into());
                }
                raw_ungrouped
            }
        };

        tx.execute(
            "UPDATE [Groups] SET ParentId = ?1 WHERE ParentId = ?2 COLLATE NOCASE;",
            params![parent_id, &raw_id],
        )?;
        tx.execute(
            "UPDATE Servers SET GroupId = ?1 WHERE GroupId = ?2 COLLATE NOCASE;",
            params![&fallback_group_id, &raw_id],
        )?;
        tx.execute("DELETE FROM [Groups] WHERE Id = ?1 COLLATE NOCASE;", [&raw_id])?;
        tx.commit()?;
        Ok(())
    }
}

pub struct ServerRepository {
    factory: SqliteConnectionFactory,
}

impl ServerRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<Server>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Id, GroupId, Name, Host, Port, OsType, Protocol, Notes, TagsJson, CredentialProfileId, GatewayProfileId, SettingsJson, SortOrder, CreatedAt, UpdatedAt FROM Servers ORDER BY SortOrder, Name;",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i32>(4)?,
                r.get::<_, i32>(5)?,
                r.get::<_, i32>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, i32>(12)?,
                r.get::<_, String>(13)?,
                r.get::<_, String>(14)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id, gid, name, host, port, os, proto, notes, tags, cred, gw, settings, sort, created, updated) = item?;
            out.push(Server {
                id: parse_db_uuid(&id)?,
                group_id: parse_db_uuid(&gid)?,
                name,
                host,
                port: u16::try_from(port).unwrap_or(3389),
                os_type: OsType::from_i32(os),
                protocol: ConnectionProtocol::from_i32(proto),
                notes,
                tags_json: tags,
                credential_profile_id: parse_opt_uuid(cred)?,
                gateway_profile_id: parse_opt_uuid(gw)?,
                settings_json: settings,
                sort_order: sort,
                created_at: parse_dt(&created),
                updated_at: parse_dt(&updated),
            });
        }
        Ok(out)
    }

    pub fn add(&self, server: &Server) -> Result<(), StorageError> {
        validate_server(server)?;
        let conn = self.factory.open()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO Servers(Id, GroupId, Name, Host, Port, OsType, Protocol, Notes, TagsJson, CredentialProfileId, GatewayProfileId, SettingsJson, SortOrder, CreatedAt, UpdatedAt) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?14);",
            params![
                format_db_uuid(&server.id),
                format_db_uuid(&server.group_id),
                server.name.trim(),
                server.host.trim(),
                server.port as i32,
                server.os_type.as_i32(),
                server.protocol.as_i32(),
                server.notes,
                server.tags_json,
                server.credential_profile_id.as_ref().map(format_db_uuid),
                server.gateway_profile_id.as_ref().map(format_db_uuid),
                server.settings_json,
                server.sort_order,
                now
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, server: &Server) -> Result<(), StorageError> {
        validate_server(server)?;
        let conn = self.factory.open()?;
        let changed = conn.execute(
            "UPDATE Servers SET GroupId=?1, Name=?2, Host=?3, Port=?4, OsType=?5, Protocol=?6, Notes=?7, TagsJson=?8, CredentialProfileId=?9, GatewayProfileId=?10, SettingsJson=?11, SortOrder=?12, UpdatedAt=?13 WHERE Id=?14 COLLATE NOCASE;",
            params![
                format_db_uuid(&server.group_id),
                server.name.trim(),
                server.host.trim(),
                server.port as i32,
                server.os_type.as_i32(),
                server.protocol.as_i32(),
                server.notes,
                server.tags_json,
                server.credential_profile_id.as_ref().map(format_db_uuid),
                server.gateway_profile_id.as_ref().map(format_db_uuid),
                server.settings_json,
                server.sort_order,
                Utc::now().to_rfc3339(),
                format_db_uuid(&server.id)
            ],
        )?;
        if changed != 1 {
            return Err(DomainError::NotFound("服务器不存在或已被删除。".into()).into());
        }
        Ok(())
    }

    pub fn delete(&self, id: &Uuid) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "DELETE FROM Servers WHERE Id=?1 COLLATE NOCASE;",
            [format_db_uuid(id)],
        )?;
        Ok(())
    }
}

pub struct CredentialProfileRepository {
    factory: SqliteConnectionFactory,
}

impl CredentialProfileRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<CredentialProfile>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Id, Name, Username, Domain, Ciphertext IS NOT NULL, AuthType, KeyPath, CreatedAt, UpdatedAt FROM CredentialProfiles ORDER BY Name;",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, i32>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id, name, username, domain, has_password, auth, key_path, created, updated) = item?;
            out.push(CredentialProfile {
                id: parse_db_uuid(&id)?,
                name,
                username,
                domain,
                auth_type: SshAuthType::from_i32(auth),
                key_path,
                has_password,
                created_at: parse_dt(&created),
                updated_at: parse_dt(&updated),
            });
        }
        Ok(out)
    }

    pub fn add(&self, profile: &CredentialProfile) -> Result<(), StorageError> {
        if profile.name.trim().is_empty() || profile.username.trim().is_empty() {
            return Err(DomainError::Validation("凭据名称与用户名不能为空。".into()).into());
        }
        let conn = self.factory.open()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO CredentialProfiles(Id, Name, Username, Domain, AuthType, KeyPath, CreatedAt, UpdatedAt) VALUES(?1,?2,?3,?4,?5,?6,?7,?7);",
            params![
                format_db_uuid(&profile.id),
                profile.name.trim(),
                profile.username.trim(),
                profile.domain,
                profile.auth_type.as_i32(),
                profile.key_path,
                now
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, profile: &CredentialProfile) -> Result<(), StorageError> {
        if profile.name.trim().is_empty() || profile.username.trim().is_empty() {
            return Err(DomainError::Validation("凭据名称与用户名不能为空。".into()).into());
        }
        let conn = self.factory.open()?;
        let changed = conn.execute(
            "UPDATE CredentialProfiles SET Name=?1, Username=?2, Domain=?3, AuthType=?4, KeyPath=?5, UpdatedAt=?6 WHERE Id=?7 COLLATE NOCASE;",
            params![
                profile.name.trim(),
                profile.username.trim(),
                profile.domain,
                profile.auth_type.as_i32(),
                profile.key_path,
                Utc::now().to_rfc3339(),
                format_db_uuid(&profile.id)
            ],
        )?;
        if changed != 1 {
            return Err(DomainError::NotFound("凭据档案不存在。".into()).into());
        }
        Ok(())
    }

    /// 红线 #5：被引用的凭据（服务器 / 网关 / 分组继承 / 全局默认）严禁静默删除。
    pub fn delete(&self, id: &Uuid) -> Result<(), StorageError> {
        let mut conn = self.factory.open()?;
        let id_str = format_db_uuid(id);
        let tx = conn.transaction()?;
        let server_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM Servers WHERE CredentialProfileId = ?1 COLLATE NOCASE;",
            [&id_str],
            |r| r.get(0),
        )?;
        let gw_refs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM GatewayProfiles WHERE CredentialProfileId = ?1 COLLATE NOCASE;",
            [&id_str],
            |r| r.get(0),
        )?;
        let mut group_refs: i64 = 0;
        {
            let mut stmt = tx.prepare("SELECT SettingsJson FROM [Groups] WHERE SettingsJson IS NOT NULL;")?;
            let rows = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
            for row in rows {
                if let Some(json) = row?
                    && GroupSettings::parse(Some(&json)).credential_profile_id == Some(*id)
                {
                    group_refs += 1;
                }
            }
        }
        let global_default_ref: bool = tx
            .query_row(
                "SELECT ValueJson FROM AppSettings WHERE [Key] = 'credentials.defaultProfileId';",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .and_then(|raw| parse_db_uuid(raw.trim().trim_matches('"')).ok())
            .is_some_and(|cid| cid == *id);

        if server_refs > 0 || gw_refs > 0 || group_refs > 0 || global_default_ref {
            let mut parts = Vec::new();
            if server_refs > 0 { parts.push(format!("{server_refs} 台服务器")); }
            if gw_refs > 0 { parts.push(format!("{gw_refs} 个网关")); }
            if group_refs > 0 { parts.push(format!("{group_refs} 个分组继承")); }
            if global_default_ref { parts.push("全局默认凭据".into()); }
            return Err(DomainError::Conflict(format!(
                "该凭据档案正被{}引用，请先解除引用再删除。",
                parts.join("、")
            ))
            .into());
        }
        tx.execute("DELETE FROM CredentialProfiles WHERE Id=?1 COLLATE NOCASE;", [&id_str])?;
        tx.commit()?;
        Ok(())
    }
}

pub struct GatewayProfileRepository {
    factory: SqliteConnectionFactory,
}

impl GatewayProfileRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<GatewayProfile>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Id, Name, Hostname, Port, CredentialProfileId, SettingsJson FROM GatewayProfiles ORDER BY Name;",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i32>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id, name, hostname, port, cred, settings) = item?;
            out.push(GatewayProfile {
                id: parse_db_uuid(&id)?,
                name,
                hostname,
                port: u16::try_from(port).unwrap_or(443),
                credential_profile_id: parse_opt_uuid(cred)?,
                settings_json: settings,
            });
        }
        Ok(out)
    }

    /// 删除网关时自动将引用该网关的服务器置空回落直连。
    pub fn delete(&self, id: &Uuid) -> Result<(), StorageError> {
        let mut conn = self.factory.open()?;
        let id_str = format_db_uuid(id);
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE Servers SET GatewayProfileId = NULL WHERE GatewayProfileId = ?1 COLLATE NOCASE;",
            [&id_str],
        )?;
        tx.execute("DELETE FROM GatewayProfiles WHERE Id = ?1 COLLATE NOCASE;", [&id_str])?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert(&self, gw: &GatewayProfile) -> Result<(), StorageError> {
        if gw.name.trim().is_empty() || gw.hostname.trim().is_empty() || gw.port == 0 {
            return Err(DomainError::Validation("网关名称、主机地址与端口不能为空。".into()).into());
        }
        let conn = self.factory.open()?;
        conn.execute(
            "INSERT INTO GatewayProfiles(Id, Name, Hostname, Port, CredentialProfileId, SettingsJson) VALUES(?1,?2,?3,?4,?5,?6) \
             ON CONFLICT(Id) DO UPDATE SET Name=excluded.Name, Hostname=excluded.Hostname, Port=excluded.Port, CredentialProfileId=excluded.CredentialProfileId, SettingsJson=excluded.SettingsJson;",
            params![
                format_db_uuid(&gw.id),
                gw.name.trim(),
                gw.hostname.trim(),
                gw.port as i32,
                gw.credential_profile_id.as_ref().map(format_db_uuid),
                gw.settings_json
            ],
        )?;
        Ok(())
    }
}

pub struct SettingsRepository {
    factory: SqliteConnectionFactory,
}

impl SettingsRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all_app_settings(&self) -> Result<std::collections::HashMap<String, String>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare("SELECT [Key], ValueJson FROM AppSettings;")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
        let mut map = std::collections::HashMap::new();
        for item in rows {
            let (k, v) = item?;
            if let Some(val) = v {
                map.insert(k, val);
            }
        }
        Ok(map)
    }

    pub fn get_app_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = self.factory.open()?;
        let val = conn
            .query_row("SELECT ValueJson FROM AppSettings WHERE [Key]=?1;", [key], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(val)
    }

    pub fn set_app_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "INSERT INTO AppSettings([Key], ValueJson, UpdatedAt) VALUES(?1,?2,?3) ON CONFLICT([Key]) DO UPDATE SET ValueJson=excluded.ValueJson, UpdatedAt=excluded.UpdatedAt;",
            params![key, value, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_ui_state(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = self.factory.open()?;
        let val = conn
            .query_row("SELECT ValueJson FROM UiState WHERE [Key]=?1;", [key], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(val)
    }

    pub fn set_ui_state(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "INSERT INTO UiState([Key], ValueJson) VALUES(?1,?2) ON CONFLICT([Key]) DO UPDATE SET ValueJson=excluded.ValueJson;",
            params![key, value],
        )?;
        Ok(())
    }
}

pub struct KnownHostRepository {
    factory: SqliteConnectionFactory,
}

impl KnownHostRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<SshKnownHost>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Host, Port, Fingerprint, KeyTypeName, FirstTrustedAt FROM KnownHosts ORDER BY Host, Port;",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i32>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (h, p, fp, kt, dt) = item?;
            out.push(SshKnownHost {
                host: h,
                port: u16::try_from(p).unwrap_or(22),
                fingerprint: fp,
                key_type_name: kt,
                first_trusted_at: parse_dt(&dt),
            });
        }
        Ok(out)
    }

    pub fn find(&self, host: &str, port: u16) -> Result<Option<SshKnownHost>, StorageError> {
        let conn = self.factory.open()?;
        let row = conn
            .query_row(
                "SELECT Host, Port, Fingerprint, KeyTypeName, FirstTrustedAt FROM KnownHosts WHERE Host=?1 AND Port=?2;",
                params![host, port as i32],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i32>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(h, p, fp, kt, dt)| SshKnownHost {
            host: h,
            port: u16::try_from(p).unwrap_or(22),
            fingerprint: fp,
            key_type_name: kt,
            first_trusted_at: parse_dt(&dt),
        }))
    }

    pub fn upsert(&self, entry: &SshKnownHost) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "INSERT INTO KnownHosts(Host, Port, Fingerprint, KeyTypeName, FirstTrustedAt) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(Host, Port) DO UPDATE SET Fingerprint=excluded.Fingerprint, KeyTypeName=excluded.KeyTypeName, FirstTrustedAt=excluded.FirstTrustedAt;",
            params![
                entry.host,
                entry.port as i32,
                entry.fingerprint,
                entry.key_type_name,
                entry.first_trusted_at.to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn delete(&self, host: &str, port: u16) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "DELETE FROM KnownHosts WHERE Host=?1 AND Port=?2;",
            params![host, port as i32],
        )?;
        Ok(())
    }
}

pub struct SmartGroupRepository {
    factory: SqliteConnectionFactory,
}

impl SmartGroupRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<SmartGroup>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare("SELECT Id, Name, RuleJson, SortOrder FROM SmartGroups ORDER BY SortOrder, Name;")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i32>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id, name, rule_json, sort_order) = item?;
            out.push(SmartGroup {
                id: parse_db_uuid(&id)?,
                name,
                rule_json,
                sort_order,
            });
        }
        Ok(out)
    }

    pub fn upsert(&self, sg: &SmartGroup) -> Result<(), StorageError> {
        if sg.name.trim().is_empty() {
            return Err(DomainError::Validation("智能分组名称不能为空。".into()).into());
        }
        let conn = self.factory.open()?;
        conn.execute(
            "INSERT INTO SmartGroups(Id, Name, RuleJson, SortOrder) VALUES(?1,?2,?3,?4) \
             ON CONFLICT(Id) DO UPDATE SET Name=excluded.Name, RuleJson=excluded.RuleJson, SortOrder=excluded.SortOrder;",
            params![format_db_uuid(&sg.id), sg.name.trim(), sg.rule_json, sg.sort_order],
        )?;
        Ok(())
    }

    pub fn delete(&self, id: &Uuid) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "DELETE FROM SmartGroups WHERE Id=?1 COLLATE NOCASE;",
            [format_db_uuid(id)],
        )?;
        Ok(())
    }
}

pub struct SelfHostedRelayRepository {
    factory: SqliteConnectionFactory,
}

impl SelfHostedRelayRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<SelfHostedRelay>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT Id, Name, WsUrl, ServerPubkeyHex, ConnectionMode, AccessKeyCiphertext IS NOT NULL FROM SelfHostedRelays ORDER BY Name;",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (id, name, ws_url, pubkey, mode, has_key) = item?;
            out.push(SelfHostedRelay {
                id: parse_db_uuid(&id)?,
                name,
                ws_url,
                server_pubkey_hex: pubkey,
                connection_mode: mode,
                has_access_key: has_key,
            });
        }
        Ok(out)
    }

    pub fn upsert(&self, relay: &SelfHostedRelay) -> Result<(), StorageError> {
        if relay.name.trim().is_empty() || relay.ws_url.trim().is_empty() {
            return Err(DomainError::Validation("中继节点名称和 WebSocket 地址不能为空。".into()).into());
        }
        let conn = self.factory.open()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO SelfHostedRelays(Id, Name, WsUrl, ServerPubkeyHex, ConnectionMode, CreatedAt, UpdatedAt) VALUES(?1,?2,?3,?4,?5,?6,?6) \
             ON CONFLICT(Id) DO UPDATE SET Name=excluded.Name, WsUrl=excluded.WsUrl, ServerPubkeyHex=excluded.ServerPubkeyHex, ConnectionMode=excluded.ConnectionMode, UpdatedAt=excluded.UpdatedAt;",
            params![
                format_db_uuid(&relay.id),
                relay.name.trim(),
                relay.ws_url.trim(),
                relay.server_pubkey_hex,
                if relay.connection_mode.trim().is_empty() { "auto" } else { relay.connection_mode.trim() },
                now
            ],
        )?;
        Ok(())
    }

    pub fn delete(&self, id: &Uuid) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute(
            "DELETE FROM SelfHostedRelays WHERE Id=?1 COLLATE NOCASE;",
            [format_db_uuid(id)],
        )?;
        Ok(())
    }
}

pub struct KrpKnownHostRepository {
    factory: SqliteConnectionFactory,
}

impl KrpKnownHostRepository {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn get_all(&self) -> Result<Vec<KrpKnownHost>, StorageError> {
        let conn = self.factory.open()?;
        let mut stmt = conn.prepare(
            "SELECT HostId, Name, Fingerprint, PubkeyHex, FirstTrustedAt FROM KrpKnownHosts ORDER BY Name, HostId;",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (host_id, name, fp, pk, dt) = item?;
            out.push(KrpKnownHost {
                host_id,
                name,
                fingerprint: fp,
                pubkey_hex: pk,
                first_trusted_at: parse_dt(&dt),
            });
        }
        Ok(out)
    }

    pub fn upsert(&self, entry: &KrpKnownHost) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        let host_id = entry.host_id.trim();
        conn.execute(
            "INSERT INTO KrpKnownHosts(HostId, Name, Fingerprint, PubkeyHex, FirstTrustedAt) VALUES(?1,?2,?3,?4,?5) \
             ON CONFLICT(HostId) DO UPDATE SET \
               Name=excluded.Name, \
               Fingerprint=excluded.Fingerprint, \
               PubkeyHex=excluded.PubkeyHex, \
               FirstTrustedAt=CASE WHEN KrpKnownHosts.Fingerprint = excluded.Fingerprint THEN KrpKnownHosts.FirstTrustedAt ELSE excluded.FirstTrustedAt END;",
            params![
                host_id,
                entry.name,
                entry.fingerprint,
                entry.pubkey_hex,
                entry.first_trusted_at.to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn delete(&self, host_id: &str) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        conn.execute("DELETE FROM KrpKnownHosts WHERE HostId=?1;", [host_id.trim()])?;
        Ok(())
    }
}

fn validate_server(server: &Server) -> Result<(), DomainError> {
    if server.name.trim().is_empty() {
        return Err(DomainError::Validation("服务器名称不能为空。".into()));
    }
    if server.host.trim().is_empty() {
        return Err(DomainError::Validation("主机地址不能为空。".into()));
    }
    if server.port == 0 {
        return Err(DomainError::Validation("端口号必须在 1–65535 之间。".into()));
    }
    Ok(())
}

fn parse_opt_uuid(raw: Option<String>) -> Result<Option<Uuid>, StorageError> {
    match raw {
        Some(s) if !s.trim().is_empty() => Ok(Some(parse_db_uuid(&s)?)),
        _ => Ok(None),
    }
}

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}
