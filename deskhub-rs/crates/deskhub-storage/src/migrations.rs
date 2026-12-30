use std::path::PathBuf;

use chrono::Utc;
use rusqlite::{Connection, Transaction};

use crate::{SqliteConnectionFactory, StorageError};

pub struct MigrationSpec {
    pub version: i32,
    pub name: &'static str,
    pub up: fn(&Transaction<'_>) -> Result<(), StorageError>,
}

/// 红线 #1 & #2：单一迁移注册源；已落库迁移永久冻结，新增必须开新号（v5+）并幂等检查。
pub const ALL_MIGRATIONS: &[MigrationSpec] = &[
    MigrationSpec {
        version: 1,
        name: "初始建库",
        up: migration_001_initial,
    },
    MigrationSpec {
        version: 3,
        name: "Linux/SSH 支持（OsType + 已知主机）",
        up: migration_003_linux_ssh,
    },
    MigrationSpec {
        version: 4,
        name: "SSH 私钥认证（凭据 AuthType/KeyPath）",
        up: migration_004_ssh_key_auth,
    },
    MigrationSpec {
        version: 5,
        name: "KuKu Remote (KRP) 主控集成（Protocol + SelfHostedRelays + KrpKnownHosts）",
        up: migration_005_krp_support,
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaMigrationStatus {
    FreshDatabaseCreated,
    Upgraded,
    AlreadyCurrent,
    Corrupted,
    UnknownDatabase,
}

#[derive(Debug, Clone)]
pub struct SchemaMigrationResult {
    pub status: SchemaMigrationStatus,
    pub from_version: i32,
    pub to_version: i32,
    pub backup_path: Option<PathBuf>,
    pub error_message: Option<String>,
}

pub struct SchemaMigrator {
    factory: SqliteConnectionFactory,
}

impl SchemaMigrator {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn latest_version() -> i32 {
        ALL_MIGRATIONS.last().map(|m| m.version).unwrap_or(0)
    }

    pub fn migrate(&self) -> Result<SchemaMigrationResult, StorageError> {
        let mut conn = self.factory.open()?;

        // 先做完整性与结构探测，确认不是损坏或非 DeskHub 数据库后才切换 WAL，确保真正做到“原库未被修改”
        let integrity: String = conn.query_row("PRAGMA quick_check;", [], |r| r.get(0))?;
        if !integrity.eq_ignore_ascii_case("ok") {
            return Ok(SchemaMigrationResult {
                status: SchemaMigrationStatus::Corrupted,
                from_version: 0,
                to_version: 0,
                backup_path: None,
                error_message: Some(format!(
                    "数据库完整性检查失败：{integrity}。原库未被修改，请从备份恢复。"
                )),
            });
        }

        let has_schema_versions = table_exists(&conn, "SchemaVersions")?;
        let user_tables = count_user_tables(&conn)?;

        if !has_schema_versions && user_tables == 0 {
            let _: String = conn.query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;
            let to = apply_migrations(&mut conn, 0)?;
            return Ok(SchemaMigrationResult {
                status: SchemaMigrationStatus::FreshDatabaseCreated,
                from_version: 0,
                to_version: to,
                backup_path: None,
                error_message: None,
            });
        }

        if !has_schema_versions {
            return Ok(SchemaMigrationResult {
                status: SchemaMigrationStatus::UnknownDatabase,
                from_version: 0,
                to_version: 0,
                backup_path: None,
                error_message: Some("检测到未知结构的数据库文件（缺少 SchemaVersions 表）。".into()),
            });
        }

        let current: i32 = conn.query_row(
            "SELECT COALESCE(MAX(Version), 0) FROM SchemaVersions;",
            [],
            |r| r.get(0),
        )?;
        let latest = Self::latest_version();

        if current > latest {
            return Err(StorageError::InvalidState(format!(
                "数据库版本 v{current} 高于当前程序支持的 v{latest}，拒绝降级。"
            )));
        }

        let _: String = conn.query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;

        if current == latest {
            return Ok(SchemaMigrationResult {
                status: SchemaMigrationStatus::AlreadyCurrent,
                from_version: current,
                to_version: current,
                backup_path: None,
                error_message: None,
            });
        }

        let backup_path = self.backup_before_upgrade(current)?;
        let to = apply_migrations(&mut conn, current)?;
        Ok(SchemaMigrationResult {
            status: SchemaMigrationStatus::Upgraded,
            from_version: current,
            to_version: to,
            backup_path: Some(backup_path),
            error_message: None,
        })
    }

    fn backup_before_upgrade(&self, from_version: i32) -> Result<PathBuf, StorageError> {
        let backup_dir = self
            .factory
            .database_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("backups"))
            .unwrap_or_else(|| PathBuf::from("backups"));
        std::fs::create_dir_all(&backup_dir)?;
        let stamp = Utc::now().format("%Y%m%d-%H%M%S");
        let dst = backup_dir.join(format!("deskhub-v{from_version}-{stamp}.db"));
        self.factory.online_backup_to(&dst)?;
        Ok(dst)
    }
}

fn apply_migrations(conn: &mut Connection, current: i32) -> Result<i32, StorageError> {
    let mut ver = current;
    for m in ALL_MIGRATIONS.iter().filter(|m| m.version > current) {
        let tx = conn.transaction()?;
        (m.up)(&tx)?;
        tx.execute(
            "INSERT OR REPLACE INTO SchemaVersions(Version, AppliedAt) VALUES(?1, ?2);",
            rusqlite::params![m.version, Utc::now().to_rfc3339()],
        )?;
        tx.commit()?;
        ver = m.version;
    }
    Ok(ver)
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, StorageError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1;",
        [name],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

fn count_user_tables(conn: &Connection) -> Result<i64, StorageError> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%';",
        [],
        |r| r.get(0),
    )?;
    Ok(count)
}

fn has_column(tx: &Transaction<'_>, table: &str, col: &str) -> Result<bool, StorageError> {
    let mut stmt = tx.prepare(&format!("PRAGMA table_info({table});"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(col) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migration_001_initial(tx: &Transaction<'_>) -> Result<(), StorageError> {
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS SchemaVersions (
            Version    INTEGER PRIMARY KEY,
            AppliedAt  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS [Groups] (
            Id           TEXT PRIMARY KEY,
            ParentId     TEXT NULL REFERENCES [Groups](Id),
            Name         TEXT NOT NULL,
            SortOrder    INTEGER NOT NULL DEFAULT 0,
            SettingsJson TEXT NULL,
            CreatedAt    TEXT NOT NULL,
            UpdatedAt    TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS IX_Groups_ParentId ON [Groups](ParentId);

        CREATE TABLE IF NOT EXISTS Servers (
            Id                  TEXT PRIMARY KEY,
            GroupId             TEXT NOT NULL REFERENCES [Groups](Id),
            Name                TEXT NOT NULL,
            Host                TEXT NOT NULL,
            Port                INTEGER NOT NULL DEFAULT 3389,
            Notes               TEXT NULL,
            TagsJson            TEXT NULL,
            CredentialProfileId TEXT NULL,
            GatewayProfileId    TEXT NULL,
            SettingsJson        TEXT NULL,
            SortOrder           INTEGER NOT NULL DEFAULT 0,
            CreatedAt           TEXT NOT NULL,
            UpdatedAt           TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS IX_Servers_GroupId ON Servers(GroupId);
        CREATE INDEX IF NOT EXISTS IX_Servers_CredentialProfileId ON Servers(CredentialProfileId);
        CREATE INDEX IF NOT EXISTS IX_Servers_GatewayProfileId ON Servers(GatewayProfileId);

        CREATE TABLE IF NOT EXISTS CredentialProfiles (
            Id            TEXT PRIMARY KEY,
            Name          TEXT NOT NULL,
            Username      TEXT NOT NULL,
            Domain        TEXT NULL,
            Ciphertext    BLOB NULL,
            Nonce         BLOB NULL,
            Tag           BLOB NULL,
            CryptoVersion INTEGER NOT NULL DEFAULT 1,
            CreatedAt     TEXT NOT NULL,
            UpdatedAt     TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS KeySlots (
            Id            TEXT PRIMARY KEY,
            SlotType      TEXT NOT NULL,
            WrappedDek    BLOB NOT NULL,
            Salt          BLOB NOT NULL,
            Nonce         BLOB NOT NULL,
            Tag           BLOB NOT NULL,
            KdfName       TEXT NOT NULL,
            KdfParamsJson TEXT NOT NULL,
            CryptoVersion INTEGER NOT NULL DEFAULT 1
        );

        CREATE TABLE IF NOT EXISTS GatewayProfiles (
            Id                  TEXT PRIMARY KEY,
            Name                TEXT NOT NULL,
            Hostname            TEXT NOT NULL,
            Port                INTEGER NOT NULL DEFAULT 443,
            CredentialProfileId TEXT NULL,
            SettingsJson        TEXT NULL
        );

        CREATE TABLE IF NOT EXISTS AppSettings (
            [Key]      TEXT PRIMARY KEY,
            ValueJson  TEXT NULL,
            UpdatedAt  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS UiState (
            [Key]     TEXT PRIMARY KEY,
            ValueJson TEXT NULL
        );

        CREATE TABLE IF NOT EXISTS Favorites (
            ServerId  TEXT PRIMARY KEY REFERENCES Servers(Id) ON DELETE CASCADE,
            SortOrder INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS RecentConnections (
            ServerId        TEXT PRIMARY KEY REFERENCES Servers(Id) ON DELETE CASCADE,
            LastConnectedAt TEXT NOT NULL,
            ResultCode      INTEGER NULL,
            ConnectionCount INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS SessionHistory (
            Id        TEXT PRIMARY KEY,
            ServerId  TEXT NOT NULL REFERENCES Servers(Id) ON DELETE CASCADE,
            StartAt   TEXT NOT NULL,
            EndAt     TEXT NULL,
            EndReason TEXT NULL,
            ErrorCode TEXT NULL
        );
        CREATE INDEX IF NOT EXISTS IX_SessionHistory_ServerId ON SessionHistory(ServerId);

        CREATE TABLE IF NOT EXISTS SmartGroups (
            Id        TEXT PRIMARY KEY,
            Name      TEXT NOT NULL,
            RuleJson  TEXT NOT NULL,
            SortOrder INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS AuditEvents (
            Id          TEXT PRIMARY KEY,
            At          TEXT NOT NULL,
            Action      TEXT NOT NULL,
            TargetId    TEXT NULL,
            Result      TEXT NOT NULL,
            DetailsJson TEXT NULL
        );
        CREATE INDEX IF NOT EXISTS IX_AuditEvents_At ON AuditEvents(At);
        "#,
    )?;
    Ok(())
}

fn migration_003_linux_ssh(tx: &Transaction<'_>) -> Result<(), StorageError> {
    if !has_column(tx, "Servers", "OsType")? {
        tx.execute(
            "ALTER TABLE Servers ADD COLUMN OsType INTEGER NOT NULL DEFAULT 0;",
            [],
        )?;
    }
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS KnownHosts (
            Host           TEXT NOT NULL,
            Port           INTEGER NOT NULL,
            Fingerprint    TEXT NOT NULL,
            KeyTypeName    TEXT NOT NULL,
            FirstTrustedAt TEXT NOT NULL,
            PRIMARY KEY (Host, Port)
        );
        "#,
    )?;
    Ok(())
}

fn migration_004_ssh_key_auth(tx: &Transaction<'_>) -> Result<(), StorageError> {
    if !has_column(tx, "CredentialProfiles", "AuthType")? {
        tx.execute(
            "ALTER TABLE CredentialProfiles ADD COLUMN AuthType INTEGER NOT NULL DEFAULT 0;",
            [],
        )?;
    }
    if !has_column(tx, "CredentialProfiles", "KeyPath")? {
        tx.execute(
            "ALTER TABLE CredentialProfiles ADD COLUMN KeyPath TEXT NULL;",
            [],
        )?;
    }
    Ok(())
}

/// P4.5 Schema v5 迁移（严格遵守红线 #1/#2：幂等检查列存在 + IF NOT EXISTS，零破坏升级老 v1~v4 库）。
fn migration_005_krp_support(tx: &Transaction<'_>) -> Result<(), StorageError> {
    if !has_column(tx, "Servers", "Protocol")? {
        tx.execute(
            "ALTER TABLE Servers ADD COLUMN Protocol INTEGER NOT NULL DEFAULT 0;",
            [],
        )?;
    }
    tx.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS SelfHostedRelays (
            Id                  TEXT PRIMARY KEY,
            Name                TEXT NOT NULL,
            WsUrl               TEXT NOT NULL,
            ServerPubkeyHex     TEXT NULL,
            ConnectionMode      TEXT NOT NULL DEFAULT 'auto',
            AccessKeyCiphertext BLOB NULL,
            AccessKeyNonce      BLOB NULL,
            AccessKeyTag        BLOB NULL,
            CreatedAt           TEXT NOT NULL,
            UpdatedAt           TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS KrpKnownHosts (
            HostId          TEXT PRIMARY KEY,
            Name            TEXT NOT NULL,
            Fingerprint     TEXT NOT NULL,
            PubkeyHex       TEXT NOT NULL,
            FirstTrustedAt  TEXT NOT NULL
        );
        "#,
    )?;
    Ok(())
}
