use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use deskhub_storage::{CredentialVault, DatabaseOptions, SqliteConnectionFactory, StorageError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const FORMAT_VERSION: i32 = 1;
const DB_ENTRY_NAME: &str = "database.db";
const MANIFEST_ENTRY_NAME: &str = "manifest.json";

#[derive(Debug, Error)]
pub enum MigrationPackageError {
    #[error("I/O 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("压缩包错误：{0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("存储错误：{0}")]
    Storage(#[from] StorageError),
    #[error("{0}")]
    InvalidPackage(String),
    #[error("{0}")]
    VaultRejected(String),
}

/// 与原 .NET `MigrationManifest` 100% 兼容（PascalCase JSON 键名）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct MigrationManifest {
    pub format_version: i32,
    pub app_version: Option<String>,
    pub exported_at: String,
    pub group_count: i64,
    pub server_count: i64,
    pub credential_count: i64,
    pub db_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationImportReport {
    pub groups: i64,
    pub servers: i64,
    pub credentials: i64,
    pub backup_path: PathBuf,
    pub note: String,
}

/// 加密迁移包服务（`.deskhubbk`），与 .NET 版 `MigrationPackageService` 格式完全互通。
pub struct MigrationPackageService {
    factory: SqliteConnectionFactory,
}

impl MigrationPackageService {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self { factory }
    }

    pub fn export(&self, package_path: &Path) -> Result<MigrationManifest, MigrationPackageError> {
        let temp_db = std::env::temp_dir().join(format!("deskhub-export-{}.db", Uuid::new_v4().simple()));
        let res = (|| -> Result<MigrationManifest, MigrationPackageError> {
            self.factory.online_backup_to(&temp_db)?;

            let temp_factory = SqliteConnectionFactory::new(DatabaseOptions {
                database_path: temp_db.clone(),
                busy_timeout_ms: 5_000,
            })?;
            let (groups, servers, credentials) = count_all(&temp_factory)?;
            let db_sha256 = sha256_file_upper(&temp_db)?;

            let manifest = MigrationManifest {
                format_version: FORMAT_VERSION,
                app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
                exported_at: Utc::now().to_rfc3339(),
                group_count: groups,
                server_count: servers,
                credential_count: credentials,
                db_sha256,
            };

            if let Some(parent) = package_path.parent()
                && !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            if package_path.exists() {
                fs::remove_file(package_path)?;
            }

            let file = File::create(package_path)?;
            let mut zip = ZipWriter::new(file);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

            zip.start_file(DB_ENTRY_NAME, opts)?;
            let mut db_reader = File::open(&temp_db)?;
            std::io::copy(&mut db_reader, &mut zip)?;

            zip.start_file(MANIFEST_ENTRY_NAME, opts)?;
            let manifest_json = serde_json::to_vec_pretty(&manifest)?;
            zip.write_all(&manifest_json)?;
            zip.finish()?;

            Ok(manifest)
        })();

        let _ = fs::remove_file(&temp_db);
        res
    }

    pub fn import<F>(
        &self,
        package_path: &Path,
        mut master_password_prompt: F,
    ) -> Result<MigrationImportReport, MigrationPackageError>
    where
        F: FnMut() -> Option<String>,
    {
        if !package_path.exists() {
            return Err(MigrationPackageError::InvalidPackage("迁移包文件不存在。".into()));
        }

        let work_dir = std::env::temp_dir().join(format!("deskhub-import-{}", Uuid::new_v4().simple()));
        fs::create_dir_all(&work_dir)?;

        let result = (|| -> Result<MigrationImportReport, MigrationPackageError> {
            let extracted_db = work_dir.join(DB_ENTRY_NAME);

            let file = File::open(package_path)?;
            let mut zip = ZipArchive::new(file).map_err(|e| {
                MigrationPackageError::InvalidPackage(format!("迁移包文件已损坏或不是有效的 zip 包：{e}"))
            })?;

            const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
            const MAX_DB_BYTES: u64 = 512 * 1024 * 1024;

            let manifest: MigrationManifest = {
                let entry = zip.by_name(MANIFEST_ENTRY_NAME).map_err(|_| {
                    MigrationPackageError::InvalidPackage("迁移包缺少 manifest.json，不是有效的 DeskHub 迁移包。".into())
                })?;
                if entry.size() > MAX_MANIFEST_BYTES {
                    return Err(MigrationPackageError::InvalidPackage("manifest.json 体积异常过大，已拒绝导入。".into()));
                }
                let mut buf = String::new();
                entry.take(MAX_MANIFEST_BYTES + 1).read_to_string(&mut buf)?;
                if buf.len() as u64 > MAX_MANIFEST_BYTES {
                    return Err(MigrationPackageError::InvalidPackage("manifest.json 解压后超过安全上限。".into()));
                }
                serde_json::from_str(&buf)?
            };

            if manifest.format_version > FORMAT_VERSION {
                return Err(MigrationPackageError::InvalidPackage(format!(
                    "迁移包格式版本 {} 高于本程序支持的 {}，请升级 DeskHub。",
                    manifest.format_version, FORMAT_VERSION
                )));
            }

            {
                let db_entry = zip.by_name(DB_ENTRY_NAME).map_err(|_| {
                    MigrationPackageError::InvalidPackage("迁移包缺少 database.db。".into())
                })?;
                if db_entry.size() > MAX_DB_BYTES {
                    return Err(MigrationPackageError::InvalidPackage("迁移包数据库体积超过 512MB 上限。".into()));
                }
                let mut out = File::create(&extracted_db)?;
                let copied = std::io::copy(&mut db_entry.take(MAX_DB_BYTES + 1), &mut out)?;
                if copied > MAX_DB_BYTES {
                    return Err(MigrationPackageError::InvalidPackage("迁移包数据库解压后超过 512MB 上限。".into()));
                }
            }

            // 1. 完整性校验（SHA-256）
            let actual_sha = sha256_file_upper(&extracted_db)?;
            if !actual_sha.eq_ignore_ascii_case(&manifest.db_sha256) {
                return Err(MigrationPackageError::InvalidPackage(
                    "迁移包校验失败：数据库哈希与 manifest 不符（文件可能已损坏）。".into(),
                ));
            }

            // 2. 在临时库上验证 SQLite 完整性、Schema 版本兼容性与凭据保险库（绝不先覆盖现网库！）
            let temp_factory = SqliteConnectionFactory::new(DatabaseOptions {
                database_path: extracted_db.clone(),
                busy_timeout_ms: 5_000,
            })?;
            {
                let conn = temp_factory.open()?;
                let qc: String = conn
                    .query_row("PRAGMA quick_check;", [], |r| r.get(0))
                    .map_err(StorageError::from)?;
                if !qc.eq_ignore_ascii_case("ok") {
                    return Err(MigrationPackageError::InvalidPackage(format!(
                        "迁移包内数据库完整性异常：{qc}"
                    )));
                }
                let has_sv: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='SchemaVersions';",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(StorageError::from)?;
                if has_sv == 0 {
                    return Err(MigrationPackageError::InvalidPackage(
                        "迁移包内数据库缺少 SchemaVersions 表，不是有效的 DeskHub 数据库。".into(),
                    ));
                }
                let pkg_ver: i32 = conn
                    .query_row(
                        "SELECT COALESCE(MAX(Version), 0) FROM SchemaVersions;",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(StorageError::from)?;
                let latest = deskhub_storage::SchemaMigrator::latest_version();
                if pkg_ver > latest {
                    return Err(MigrationPackageError::InvalidPackage(format!(
                        "迁移包数据库版本 v{pkg_ver} 高于当前程序支持的 v{latest}，请先升级 DeskHub。"
                    )));
                }
            }
            let slot_types = read_slot_types(&temp_factory)?;
            let sample_cred_id = read_first_encrypted_credential_id(&temp_factory)?;
            let temp_vault = CredentialVault::new(temp_factory.clone())?;

            let note = if slot_types.contains("master") {
                let master = master_password_prompt().ok_or_else(|| {
                    MigrationPackageError::VaultRejected("未提供主密码，导入已取消。".into())
                })?;
                temp_vault
                    .unlock(&master)
                    .map_err(|e| MigrationPackageError::VaultRejected(e.to_string()))?;
                if let Some(sid) = sample_cred_id {
                    let decrypted = temp_vault
                        .try_get_password(&sid)
                        .map_err(|e| MigrationPackageError::VaultRejected(e.to_string()))?;
                    if decrypted.is_none() {
                        return Err(MigrationPackageError::VaultRejected(
                            "抽样解密失败：迁移包数据可能已损坏。".into(),
                        ));
                    }
                }
                "主密码验证通过，已保存密码可在导入后继续使用。".to_string()
            } else if slot_types.contains("dpapi") {
                // 无论 CredentialProfiles 是否有密文（例如仅保存了 KRP 中继密钥），都必须验证本机能否解开 DPAPI 密钥槽
                let can_decrypt = temp_vault.ensure_writable().is_ok()
                    && match sample_cred_id {
                        Some(sid) => matches!(temp_vault.try_get_password(&sid), Ok(Some(_))),
                        None => true,
                    };
                if !can_decrypt {
                    return Err(MigrationPackageError::VaultRejected(
                        "迁移包使用原 Windows 用户的免密保护，当前账户无法解密。请在原电脑启用主密码后重新导出。".into(),
                    ));
                }
                "免密凭据验证通过（仅限原 Windows 用户）。".to_string()
            } else {
                "迁移包未设置主密码（无已保存密码）。".to_string()
            };

            drop(temp_vault);
            drop(temp_factory);

            // 3. 替换前自动在线备份当前库
            let current_db = self.factory.database_path();
            let backup_dir = current_db
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.join("backups"))
                .unwrap_or_else(|| PathBuf::from("backups"));
            fs::create_dir_all(&backup_dir)?;
            let backup_path = backup_dir.join(format!(
                "deskhub.pre-import.{}.db",
                Utc::now().format("%Y%m%d-%H%M%S")
            ));
            self.factory.online_backup_to(&backup_path)?;

            // 4. 清理旧 WAL/SHM 旁文件并经同目录临时文件替换主库，若迁移异常则自动从备份回滚
            let staged_db = current_db.with_extension("import.tmp");
            fs::copy(&extracted_db, &staged_db)?;
            remove_sqlite_sidecars(current_db);
            if let Err(e) = fs::rename(&staged_db, current_db) {
                // Windows 目标已存在时 fs::rename 可能失败，回落 copy 并清理暂存文件
                let copy_res = fs::copy(&staged_db, current_db);
                let _ = fs::remove_file(&staged_db);
                copy_res.map_err(|_| e)?;
            }
            remove_sqlite_sidecars(current_db);
            let mig_res = deskhub_storage::SchemaMigrator::new(self.factory.clone()).migrate();
            let mig_ok = match mig_res {
                Ok(ref r)
                    if !matches!(
                        r.status,
                        deskhub_storage::SchemaMigrationStatus::Corrupted
                            | deskhub_storage::SchemaMigrationStatus::UnknownDatabase
                    ) =>
                {
                    Ok(())
                }
                Ok(r) => Err(MigrationPackageError::InvalidPackage(
                    r.error_message.unwrap_or_else(|| "导入后数据库校验失败。".into()),
                )),
                Err(e) => Err(MigrationPackageError::Storage(e)),
            };
            if let Err(err) = mig_ok {
                remove_sqlite_sidecars(current_db);
                let _ = fs::copy(&backup_path, current_db);
                return Err(err);
            }

            Ok(MigrationImportReport {
                groups: manifest.group_count,
                servers: manifest.server_count,
                credentials: manifest.credential_count,
                backup_path,
                note: format!("{note}\n导入前原库已备份至 backups 目录。已自动重载目录与凭据库状态。"),
            })
        })();

        let _ = fs::remove_dir_all(&work_dir);
        result
    }
}

fn count_all(factory: &SqliteConnectionFactory) -> Result<(i64, i64, i64), StorageError> {
    let conn = factory.open()?;
    let groups: i64 = conn.query_row("SELECT COUNT(*) FROM [Groups];", [], |r| r.get(0))?;
    let servers: i64 = conn.query_row("SELECT COUNT(*) FROM Servers;", [], |r| r.get(0))?;
    let creds: i64 = conn.query_row("SELECT COUNT(*) FROM CredentialProfiles;", [], |r| r.get(0))?;
    Ok((groups, servers, creds))
}

fn read_slot_types(factory: &SqliteConnectionFactory) -> Result<HashSet<String>, StorageError> {
    let conn = factory.open()?;
    let mut stmt = conn.prepare("SELECT SlotType FROM KeySlots;")?;
    let mut rows = stmt.query([])?;
    let mut set = HashSet::new();
    while let Some(row) = rows.next()? {
        let s: String = row.get(0)?;
        set.insert(s.to_ascii_lowercase());
    }
    Ok(set)
}

fn read_first_encrypted_credential_id(
    factory: &SqliteConnectionFactory,
) -> Result<Option<Uuid>, StorageError> {
    let conn = factory.open()?;
    let mut stmt = conn.prepare(
        "SELECT Id FROM CredentialProfiles WHERE Ciphertext IS NOT NULL LIMIT 1;",
    )?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        let id_str: String = row.get(0)?;
        if let Ok(uuid) = Uuid::parse_str(&id_str) {
            return Ok(Some(uuid));
        }
    }
    Ok(None)
}

fn sha256_file_upper(path: &Path) -> Result<String, std::io::Error> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02X}");
    }
    Ok(hex)
}

fn remove_sqlite_sidecars(db_path: &Path) {
    let s = db_path.to_string_lossy();
    let _ = fs::remove_file(format!("{s}-wal"));
    let _ = fs::remove_file(format!("{s}-shm"));
}
