use std::path::{Path, PathBuf};

use rusqlite::Connection;
use thiserror::Error;

pub const PORTABLE_MARKER_FILE: &str = "deskhub.portable";
pub const DATABASE_FILE_NAME: &str = "deskhub.db";

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("SQLite 错误：{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("领域错误：{0}")]
    Domain(#[from] deskhub_domain::DomainError),
    #[error("数据库异常：{0}")]
    InvalidState(String),
}

#[derive(Debug, Clone)]
pub struct DatabaseOptions {
    pub database_path: PathBuf,
    pub busy_timeout_ms: u32,
}

impl DatabaseOptions {
    /// 与原 .NET `DatabaseLocator.Resolve` 一致：优先程序根目录 `data\deskhub.db`，
    /// 若安装目录只读（如 `Program Files`）且无强制便携标记文件，则安全回落至 `%LOCALAPPDATA%\DeskHub\data\deskhub.db`。
    pub fn resolve(override_path: Option<&Path>) -> Self {
        let database_path = if let Some(p) = override_path {
            p.to_path_buf()
        } else {
            let base = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("."));
            let portable_dir = base.join("data");
            let force_portable = base.join(PORTABLE_MARKER_FILE).exists();
            let portable_writable = is_dir_writable(&portable_dir);
            if force_portable || portable_writable {
                portable_dir.join(DATABASE_FILE_NAME)
            } else if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                PathBuf::from(local)
                    .join("DeskHub")
                    .join("data")
                    .join(DATABASE_FILE_NAME)
            } else {
                portable_dir.join(DATABASE_FILE_NAME)
            }
        };
        Self {
            database_path,
            busy_timeout_ms: 5_000,
        }
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".deskhub-write-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[derive(Debug, Clone)]
pub struct SqliteConnectionFactory {
    options: DatabaseOptions,
}

impl SqliteConnectionFactory {
    pub fn new(options: DatabaseOptions) -> Result<Self, StorageError> {
        if let Some(parent) = options.database_path.parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        Ok(Self { options })
    }

    pub fn database_path(&self) -> &Path {
        &self.options.database_path
    }

    pub fn open(&self) -> Result<Connection, StorageError> {
        let conn = Connection::open(&self.options.database_path)?;
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = {};",
            self.options.busy_timeout_ms
        ))?;
        Ok(conn)
    }

    pub fn enable_wal(&self) -> Result<(), StorageError> {
        let conn = self.open()?;
        let _: String = conn.query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;
        Ok(())
    }

    /// 使用 SQLite 在线备份 API 输出一致性快照（不受 WAL 未检查点影响，等价于 .NET `BackupDatabase`）。
    pub fn online_backup_to(&self, dest: &Path) -> Result<(), StorageError> {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        if dest.exists() {
            let _ = std::fs::remove_file(dest);
        }
        let src = self.open()?;
        let mut dst = Connection::open(dest)?;
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        backup.run_to_completion(100, std::time::Duration::from_millis(5), None)?;
        Ok(())
    }
}
