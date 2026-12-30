//! 基于 `russh-sftp` 的完整 SFTP 文件操作与流式上传下载引擎（含取消、进度回调与本地目录列表）。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::SshError;

const TRANSFER_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub permissions: u32,
    pub permissions_text: String,
    pub modified_epoch_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpDirListing {
    pub cwd: String,
    pub entries: Vec<SftpEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpTransferProgress {
    pub transfer_id: String,
    pub direction: String, // "upload" | "download"
    pub local_path: String,
    pub remote_path: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub done: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

pub struct SftpClient {
    sftp: SftpSession,
}

impl SftpClient {
    pub fn from_session(sftp: SftpSession) -> Self {
        Self { sftp }
    }

    pub async fn canonicalize(&self, path: &str) -> Result<String, SshError> {
        let trimmed = path.trim();
        let owned;
        let target = if trimmed.is_empty() || trimmed == "~" {
            "."
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            owned = format!("./{rest}");
            owned.as_str()
        } else {
            trimmed
        };
        self.sftp
            .canonicalize(target)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))
    }

    async fn expand_tilde(&self, path: &str) -> Result<String, SshError> {
        let trimmed = path.trim();
        if trimmed == "~" {
            return self.canonicalize(".").await;
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            let home = self.canonicalize(".").await?;
            return Ok(format!("{}/{}", home.trim_end_matches('/'), rest));
        }
        Ok(trimmed.to_string())
    }

    pub async fn list_dir(&self, path: &str) -> Result<SftpDirListing, SshError> {
        let cwd = self.canonicalize(path).await?;
        let read_dir = self
            .sftp
            .read_dir(&cwd)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;

        let mut entries = Vec::new();
        for item in read_dir {
            let meta = item.metadata();
            let ft = item.file_type();
            let perms = meta.permissions.unwrap_or(0);
            let name = item.file_name();
            let raw_path = item.path();
            let full_path = if raw_path.starts_with('/') {
                raw_path
            } else if cwd == "/" {
                format!("/{name}")
            } else {
                format!("{}/{}", cwd.trim_end_matches('/'), name)
            };
            let is_symlink = ft.is_symlink();
            // 符号链接（如 Linux 常见 /bin -> usr/bin、/var/run -> /run）自动探测目标是否为目录以便前端可双击进入
            let mut is_dir = ft.is_dir();
            if is_symlink
                && !is_dir
                && let Ok(target_meta) = self.sftp.metadata(&full_path).await
            {
                let t_perms = target_meta.permissions.unwrap_or(0);
                if (t_perms & 0o170000) == 0o040000 {
                    is_dir = true;
                }
            }
            entries.push(SftpEntry {
                name,
                path: full_path,
                is_dir,
                is_symlink,
                size: meta.size.unwrap_or(0),
                permissions: perms & 0o7777,
                permissions_text: format_unix_mode(perms, is_dir, is_symlink),
                modified_epoch_secs: meta.mtime.unwrap_or(0) as u64,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        Ok(SftpDirListing { cwd, entries })
    }

    pub async fn mkdir(&self, path: &str) -> Result<(), SshError> {
        let resolved = self.expand_tilde(path).await?;
        self.sftp
            .create_dir(&resolved)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))
    }

    pub async fn rename(&self, old_path: &str, new_path: &str) -> Result<(), SshError> {
        let old_res = self.expand_tilde(old_path).await?;
        let new_res = self.expand_tilde(new_path).await?;
        // 优先 posix_rename（支持原子覆盖），不支持则回退标准 rename
        match self.sftp.posix_rename(&old_res, &new_res).await {
            Ok(true) => Ok(()),
            _ => self
                .sftp
                .rename(&old_res, &new_res)
                .await
                .map_err(|e| SshError::Sftp(e.to_string())),
        }
    }

    pub async fn remove(&self, path: &str, is_dir: bool) -> Result<(), SshError> {
        let resolved = self.expand_tilde(path).await?;
        if is_dir {
            self.sftp
                .remove_dir(&resolved)
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))
        } else {
            self.sftp
                .remove_file(&resolved)
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))
        }
    }

    pub async fn chmod(&self, path: &str, mode: u32) -> Result<(), SshError> {
        let resolved = self.expand_tilde(path).await?;
        let mut attrs = FileAttributes::empty();
        attrs.permissions = Some(mode & 0o7777);
        self.sftp
            .set_metadata(&resolved, attrs)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))
    }

    pub async fn read_text(&self, path: &str, max_bytes: usize) -> Result<String, SshError> {
        let resolved = self.expand_tilde(path).await?;
        let mut file = self
            .sftp
            .open(&resolved)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        let mut out = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            if n == 0 {
                break;
            }
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n.min(remaining)]);
            if out.len() >= max_bytes {
                break;
            }
        }
        let _ = file.close().await;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// 严格读取远端 UTF-8 文本文件（供 AI `remote_edit` 使用）：若超过 `max_bytes` 或包含非法 UTF-8 字节则直接报错，绝不静默截断覆写！
    pub async fn read_text_strict(&self, path: &str, max_bytes: usize) -> Result<String, SshError> {
        let resolved = self.expand_tilde(path).await?;
        let mut file = self
            .sftp
            .open(&resolved)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        let mut out = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        let limit = max_bytes.saturating_add(1);
        loop {
            let n = file
                .read(&mut buf)
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            if n == 0 {
                break;
            }
            let remaining = limit.saturating_sub(out.len());
            out.extend_from_slice(&buf[..n.min(remaining)]);
            if out.len() > max_bytes {
                let _ = file.close().await;
                return Err(SshError::Sftp(format!(
                    "文件大小超过安全编辑上限（{} KB），拒绝截断读取。",
                    max_bytes / 1024
                )));
            }
        }
        let _ = file.close().await;
        String::from_utf8(out).map_err(|_| {
            SshError::Sftp("目标文件包含非 UTF-8 二进制字节，禁止文本编辑以防损坏。".into())
        })
    }

    pub async fn write_text(&self, path: &str, content: &str) -> Result<(), SshError> {
        let resolved = self.expand_tilde(path).await?;
        self.sftp
            .write(&resolved, content.as_bytes())
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))
    }

    pub async fn upload_file<F>(
        &self,
        local_path: &Path,
        remote_path: &str,
        cancel: Arc<AtomicBool>,
        mut on_progress: F,
    ) -> Result<u64, SshError>
    where
        F: FnMut(u64, u64),
    {
        let resolved_remote = self.expand_tilde(remote_path).await?;
        let meta = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| SshError::Sftp(format!("读取本地文件失败：{e}")))?;
        let total = meta.len();

        let mut local = tokio::fs::File::open(local_path)
            .await
            .map_err(|e| SshError::Sftp(format!("打开本地文件失败：{e}")))?;
        let mut remote = self
            .sftp
            .create(&resolved_remote)
            .await
            .map_err(|e| SshError::Sftp(format!("创建远端文件失败：{e}")))?;

        let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];
        let mut sent = 0u64;
        on_progress(0, total);
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = remote.close().await;
                let _ = self.sftp.remove_file(&resolved_remote).await;
                return Err(SshError::Cancelled);
            }
            let n = local
                .read(&mut buf)
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            if n == 0 {
                break;
            }
            remote
                .write_all(&buf[..n])
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            sent += n as u64;
            on_progress(sent, total);
        }
        remote
            .close()
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        Ok(sent)
    }

    pub async fn download_file<F>(
        &self,
        remote_path: &str,
        local_path: &Path,
        cancel: Arc<AtomicBool>,
        mut on_progress: F,
    ) -> Result<u64, SshError>
    where
        F: FnMut(u64, u64),
    {
        let resolved_remote = self.expand_tilde(remote_path).await?;
        let total = self
            .sftp
            .metadata(&resolved_remote)
            .await
            .ok()
            .and_then(|m| m.size)
            .unwrap_or(0);

        let mut remote = self
            .sftp
            .open(&resolved_remote)
            .await
            .map_err(|e| SshError::Sftp(format!("打开远端文件失败：{e}")))?;
        if let Some(parent) = local_path.parent()
            && !parent.as_os_str().is_empty() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
        let mut local = tokio::fs::File::create(local_path)
            .await
            .map_err(|e| SshError::Sftp(format!("创建本地文件失败：{e}")))?;

        let mut buf = vec![0u8; TRANSFER_CHUNK_BYTES];
        let mut received = 0u64;
        on_progress(0, total);
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = remote.close().await;
                drop(local);
                let _ = tokio::fs::remove_file(local_path).await;
                return Err(SshError::Cancelled);
            }
            let n = remote
                .read(&mut buf)
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            if n == 0 {
                break;
            }
            local
                .write_all(&buf[..n])
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            received += n as u64;
            on_progress(received, total);
        }
        local
            .flush()
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        let _ = remote.close().await;
        Ok(received)
    }
}

/// 列出本地文件目录（供底栏双栏 SFTP 面板左侧本地文件浏览器使用；支持 `__DRIVES__` 枚举 Windows 盘符与 `D:` 自动补全 `\`）。
pub fn list_local_dir(path: &str) -> Result<SftpDirListing, SshError> {
    let trimmed = path.trim();
    #[cfg(windows)]
    if trimmed == "__DRIVES__" {
        let mut entries = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).exists() {
                entries.push(SftpEntry {
                    name: format!("{}:", letter as char),
                    path: root,
                    is_dir: true,
                    is_symlink: false,
                    size: 0,
                    permissions: 0,
                    permissions_text: "drive".into(),
                    modified_epoch_secs: 0,
                });
            }
        }
        return Ok(SftpDirListing {
            cwd: "__DRIVES__".into(),
            entries,
        });
    }

    let mut target = if trimmed.is_empty() {
        std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| "C:\\".to_string())
    } else {
        trimmed.to_string()
    };

    #[cfg(windows)]
    {
        let bytes = target.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            target.push('\\');
        }
    }

    let read_dir = std::fs::read_dir(&target)
        .map_err(|e| SshError::Sftp(format!("读取本地目录失败：{e}")))?;
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let is_symlink = entry.file_type().map(|ft| ft.is_symlink()).unwrap_or(false);
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let full = entry.path().to_string_lossy().into_owned();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(SftpEntry {
            name,
            path: full,
            is_dir: meta.is_dir(),
            is_symlink,
            size: if meta.is_dir() { 0 } else { meta.len() },
            permissions: 0,
            permissions_text: if meta.is_dir() { "dir".into() } else { "file".into() },
            modified_epoch_secs: mtime,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(SftpDirListing {
        cwd: target,
        entries,
    })
}

pub fn format_unix_mode(mode: u32, is_dir: bool, is_symlink: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_symlink {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    });
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    for (mask, ch) in bits {
        s.push(if mode & mask != 0 { ch } else { '-' });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_unix_permissions_and_lists_local_dir() {
        assert_eq!(format_unix_mode(0o755, true, false), "drwxr-xr-x");
        assert_eq!(format_unix_mode(0o644, false, false), "-rw-r--r--");
        let tmp = std::env::temp_dir();
        let listing = list_local_dir(&tmp.to_string_lossy()).unwrap();
        assert!(!listing.cwd.is_empty());
    }
}
