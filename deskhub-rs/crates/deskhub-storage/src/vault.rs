use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use chrono::Utc;
use deskhub_domain::{DomainError, VaultStatus, format_aad_uuid, format_db_uuid};
use hmac::Hmac;
use parking_lot::Mutex;
use rand::RngCore;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::{SqliteConnectionFactory, StorageError};

const SLOT_TYPE_MASTER: &str = "master";
const SLOT_TYPE_DPAPI: &str = "dpapi";
const SLOT_TYPE_RECOVERY: &str = "recovery";
const KEY_SLOT_AAD: &[u8] = b"deskhub-keyslot|v1";
const DPAPI_ENTROPY: &[u8] = b"deskhub-dpapi-slot|v1";
const RECOVERY_SALT_INPUT: &[u8] = b"deskhub-recovery-salt|v1";
const CRYPTO_VERSION: i32 = 1;
const PBKDF2_ITERATIONS: u32 = 600_000;
const SALT_SIZE: usize = 16;
const NONCE_SIZE: usize = 12;
type EncryptedTriple = (Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);
const DEK_SIZE: usize = 32;
const TAG_SIZE: usize = 16;

struct VaultState {
    dek: Option<Zeroizing<Vec<u8>>>,
    status: VaultStatus,
}

struct KeySlotRow {
    id: String,
    wrapped_dek: Vec<u8>,
    salt: Vec<u8>,
    nonce: Vec<u8>,
    tag: Vec<u8>,
    kdf_params_json: String,
}

/// 100% 字节级兼容原 .NET `CredentialVault`（AES-256-GCM + PBKDF2-SHA256 600k + Win32 DPAPI + 恢复密钥）。
pub struct CredentialVault {
    factory: SqliteConnectionFactory,
    state: Mutex<VaultState>,
}

impl CredentialVault {
    pub fn new(factory: SqliteConnectionFactory) -> Result<Self, StorageError> {
        let has_master = load_slot(&factory, SLOT_TYPE_MASTER)?.is_some();
        let has_dpapi = if has_master {
            false
        } else {
            load_slot(&factory, SLOT_TYPE_DPAPI)?.is_some()
        };
        let status = if has_master {
            VaultStatus::Locked
        } else if has_dpapi {
            VaultStatus::Unlocked
        } else {
            VaultStatus::NotInitialized
        };
        Ok(Self {
            factory,
            state: Mutex::new(VaultState { dek: None, status }),
        })
    }

    pub fn status(&self) -> VaultStatus {
        self.state.lock().status
    }

    pub fn is_unlocked(&self) -> bool {
        self.state.lock().status == VaultStatus::Unlocked
    }

    pub fn is_dpapi_mode(&self) -> Result<bool, StorageError> {
        Ok(load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_none())
    }

    /// 判断当前库是否处于“从其他电脑/Windows 账户复制过来的 DPAPI 不可解密状态”。
    pub fn is_dpapi_unreadable(&self) -> bool {
        if load_slot(&self.factory, SLOT_TYPE_MASTER).ok().flatten().is_some() {
            return false;
        }
        if let Ok(Some(dpapi_slot)) = load_slot(&self.factory, SLOT_TYPE_DPAPI) {
            return unwrap_dpapi_dek(&dpapi_slot).is_err();
        }
        false
    }

    /// 跨机恢复：重建当前 Windows 用户的 DPAPI 密钥槽并清空原机不可解的旧密文（完整保留服务器/分组/用户名/中继配置）。
    pub fn reset_dpapi_vault(&self) -> Result<(), StorageError> {
        let mut guard = self.state.lock();
        if load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_some() {
            return Err(DomainError::Vault("当前处于主密码模式，请使用主密码或恢复密钥解锁。".into()).into());
        }
        let mut raw = vec![0u8; DEK_SIZE];
        rand::thread_rng().fill_bytes(&mut raw);
        let dek = Zeroizing::new(raw);
        let protected = deskhub_win32::dpapi_protect_current_user(&dek, Some(DPAPI_ENTROPY))
            .map_err(|e| DomainError::Vault(e.to_string()))?;
        {
            let mut conn = self.factory.open()?;
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM KeySlots WHERE SlotType=?1;", [SLOT_TYPE_DPAPI])?;
            tx.execute(
                "INSERT INTO KeySlots(Id, SlotType, WrappedDek, Salt, Nonce, Tag, KdfName, KdfParamsJson, CryptoVersion) VALUES(?1,?2,?3,?4,?5,?6,'PBKDF2-SHA256',?7,?8);",
                rusqlite::params![
                    format_db_uuid(&Uuid::new_v4()),
                    SLOT_TYPE_DPAPI,
                    &protected,
                    &[][..],
                    &[][..],
                    &[][..],
                    kdf_params_json(),
                    CRYPTO_VERSION
                ],
            )?;
            tx.execute(
                "UPDATE CredentialProfiles SET Ciphertext=NULL, Nonce=NULL, Tag=NULL, UpdatedAt=?1;",
                [Utc::now().to_rfc3339()],
            )?;
            let _ = tx.execute(
                "UPDATE SelfHostedRelays SET AccessKeyCiphertext=NULL, AccessKeyNonce=NULL, AccessKeyTag=NULL, UpdatedAt=?1;",
                [Utc::now().to_rfc3339()],
            );
            tx.commit()?;
        }
        guard.dek = Some(dek);
        guard.status = VaultStatus::Unlocked;
        Ok(())
    }

    /// 当底层数据库被迁移包替换后，清空内存中的旧 DEK 并按新库 KeySlots 重新判定锁定状态。
    pub fn reload(&self) -> Result<VaultStatus, StorageError> {
        let mut guard = self.state.lock();
        let has_master = load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_some();
        let has_dpapi = if has_master {
            false
        } else {
            load_slot(&self.factory, SLOT_TYPE_DPAPI)?.is_some()
        };
        guard.dek = None;
        guard.status = if has_master {
            VaultStatus::Locked
        } else if has_dpapi {
            VaultStatus::Unlocked
        } else {
            VaultStatus::NotInitialized
        };
        Ok(guard.status)
    }

    /// 供业务层在写入凭据/中继前做原子前置校验，避免未解锁时留下无密码孤儿记录。
    pub fn ensure_writable(&self) -> Result<(), StorageError> {
        let _ = self.require_unlocked_dek()?;
        Ok(())
    }

    pub fn initialize_master_password(&self, master_password: &str) -> Result<(), StorageError> {
        if master_password.is_empty() {
            return Err(DomainError::Vault("主密码不能为空。".into()).into());
        }
        let mut guard = self.state.lock();
        if load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_some() {
            return Err(DomainError::Vault("凭据库已初始化，请直接解锁或修改主密码。".into()).into());
        }

        let dpapi_slot = load_slot(&self.factory, SLOT_TYPE_DPAPI)?;
        let dek = if let Some(slot) = &dpapi_slot {
            unwrap_dpapi_dek(slot)?
        } else {
            let mut raw = vec![0u8; DEK_SIZE];
            rand::thread_rng().fill_bytes(&mut raw);
            Zeroizing::new(raw)
        };

        let mut salt = [0u8; SALT_SIZE];
        let mut nonce = [0u8; NONCE_SIZE];
        rand::thread_rng().fill_bytes(&mut salt);
        rand::thread_rng().fill_bytes(&mut nonce);

        let kek = derive_kek(master_password, &salt, PBKDF2_ITERATIONS);
        let (cipher, tag) = aead_encrypt(&kek, &nonce, &dek, KEY_SLOT_AAD)?;
        {
            let mut conn = self.factory.open()?;
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO KeySlots(Id, SlotType, WrappedDek, Salt, Nonce, Tag, KdfName, KdfParamsJson, CryptoVersion) VALUES(?1,?2,?3,?4,?5,?6,'PBKDF2-SHA256',?7,?8);",
                rusqlite::params![
                    format_db_uuid(&Uuid::new_v4()),
                    SLOT_TYPE_MASTER,
                    &cipher,
                    &salt[..],
                    &nonce[..],
                    &tag,
                    kdf_params_json(),
                    CRYPTO_VERSION
                ],
            )?;
            if dpapi_slot.is_some() {
                tx.execute("DELETE FROM KeySlots WHERE SlotType=?1;", [SLOT_TYPE_DPAPI])?;
            }
            tx.commit()?;
        }

        guard.dek = Some(dek);
        guard.status = VaultStatus::Unlocked;
        Ok(())
    }

    pub fn unlock(&self, master_password: &str) -> Result<(), StorageError> {
        let mut guard = self.state.lock();
        let slot = load_slot(&self.factory, SLOT_TYPE_MASTER)?
            .ok_or_else(|| DomainError::Vault("凭据库尚未设置主密码。".into()))?;

        let iterations = read_iterations(&slot.kdf_params_json);
        let kek = derive_kek(master_password, &slot.salt, iterations);
        let dek = aead_decrypt(&kek, &slot.nonce, &slot.wrapped_dek, &slot.tag, KEY_SLOT_AAD)
            .map_err(|_| DomainError::Vault("主密码不正确，无法解锁凭据库。".into()))?;
        if dek.len() != DEK_SIZE {
            return Err(DomainError::Vault("主密码不正确，无法解锁凭据库。".into()).into());
        }
        guard.dek = Some(dek);
        guard.status = VaultStatus::Unlocked;
        Ok(())
    }

    pub fn lock(&self) -> Result<(), StorageError> {
        let mut guard = self.state.lock();
        if load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_none() {
            return Ok(());
        }
        guard.dek = None;
        guard.status = VaultStatus::Locked;
        Ok(())
    }

    pub fn change_master_password(
        &self,
        old_password: &str,
        new_password: &str,
    ) -> Result<(), StorageError> {
        if new_password.is_empty() {
            return Err(DomainError::Vault("新主密码不能为空。".into()).into());
        }
        let mut guard = self.state.lock();
        let existing = load_slot(&self.factory, SLOT_TYPE_MASTER)?
            .ok_or_else(|| DomainError::Vault("未配置主密码槽位。".into()))?;

        // 允许在已通过恢复密钥解锁的情况下留空原主密码直接重置新主密码；若传入了原主密码则仍强制校验
        let dek = if old_password.is_empty()
            && guard.status == VaultStatus::Unlocked
            && let Some(in_mem_dek) = guard.dek.as_ref()
        {
            in_mem_dek.clone()
        } else {
            let iterations = read_iterations(&existing.kdf_params_json);
            let old_kek = derive_kek(old_password, &existing.salt, iterations);
            let decrypted = aead_decrypt(
                &old_kek,
                &existing.nonce,
                &existing.wrapped_dek,
                &existing.tag,
                KEY_SLOT_AAD,
            )
            .map_err(|_| DomainError::Vault("当前主密码不正确。".into()))?;
            if decrypted.len() != DEK_SIZE {
                return Err(DomainError::Vault("当前主密码不正确。".into()).into());
            }
            decrypted
        };

        let mut salt = [0u8; SALT_SIZE];
        let mut nonce = [0u8; NONCE_SIZE];
        rand::thread_rng().fill_bytes(&mut salt);
        rand::thread_rng().fill_bytes(&mut nonce);

        let kek = derive_kek(new_password, &salt, PBKDF2_ITERATIONS);
        let (cipher, tag) = aead_encrypt(&kek, &nonce, &dek, KEY_SLOT_AAD)?;
        update_slot(&self.factory, &existing.id, &cipher, &salt, &nonce, &tag)?;
        guard.dek = Some(dek);
        guard.status = VaultStatus::Unlocked;
        Ok(())
    }

    pub fn remove_master_password(&self) -> Result<(), StorageError> {
        let mut guard = self.state.lock();
        if load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_none() {
            return Ok(());
        }
        let dek = guard
            .dek
            .as_ref()
            .filter(|_| guard.status == VaultStatus::Unlocked)
            .ok_or_else(|| DomainError::Vault("凭据库未解锁，无法移除主密码。".into()))?;

        let protected = deskhub_win32::dpapi_protect_current_user(dek, Some(DPAPI_ENTROPY))
            .map_err(|e| DomainError::Vault(e.to_string()))?;
        {
            let mut conn = self.factory.open()?;
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM KeySlots WHERE SlotType=?1;", [SLOT_TYPE_DPAPI])?;
            tx.execute(
                "INSERT INTO KeySlots(Id, SlotType, WrappedDek, Salt, Nonce, Tag, KdfName, KdfParamsJson, CryptoVersion) VALUES(?1,?2,?3,?4,?5,?6,'PBKDF2-SHA256',?7,?8);",
                rusqlite::params![
                    format_db_uuid(&Uuid::new_v4()),
                    SLOT_TYPE_DPAPI,
                    &protected,
                    &[][..],
                    &[][..],
                    &[][..],
                    kdf_params_json(),
                    CRYPTO_VERSION
                ],
            )?;
            tx.execute("DELETE FROM KeySlots WHERE SlotType=?1;", [SLOT_TYPE_MASTER])?;
            tx.execute("DELETE FROM KeySlots WHERE SlotType=?1;", [SLOT_TYPE_RECOVERY])?;
            tx.commit()?;
        }
        guard.status = VaultStatus::Unlocked;
        Ok(())
    }

    pub fn generate_recovery_key(&self) -> Result<String, StorageError> {
        let guard = self.state.lock();
        let dek = guard
            .dek
            .as_ref()
            .filter(|_| guard.status == VaultStatus::Unlocked)
            .ok_or_else(|| DomainError::Vault("凭据库未解锁，无法生成恢复密钥。".into()))?;

        let mut key_bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut key_bytes);
        let display = format_base32_groups(&key_bytes);
        key_bytes.zeroize();

        let salt = recovery_salt();
        let kek = derive_kek(&display, &salt, PBKDF2_ITERATIONS);
        let mut nonce = [0u8; NONCE_SIZE];
        rand::thread_rng().fill_bytes(&mut nonce);
        let (cipher, tag) = aead_encrypt(&kek, &nonce, dek, KEY_SLOT_AAD)?;

        if let Some(existing) = load_slot(&self.factory, SLOT_TYPE_RECOVERY)? {
            // 始终写入本次派生的 salt，避免迁移老库里旧 salt 与新密文不匹配导致恢复密钥失效
            update_slot(&self.factory, &existing.id, &cipher, &salt, &nonce, &tag)?;
        } else {
            insert_slot(&self.factory, SLOT_TYPE_RECOVERY, &cipher, &salt, &nonce, &tag)?;
        }
        Ok(display)
    }

    pub fn unlock_with_recovery_key(&self, recovery_key: &str) -> Result<(), StorageError> {
        let mut guard = self.state.lock();
        let slot = load_slot(&self.factory, SLOT_TYPE_RECOVERY)?
            .ok_or_else(|| DomainError::Vault("未配置恢复密钥。".into()))?;
        let iterations = read_iterations(&slot.kdf_params_json);
        let kek = derive_kek(recovery_key, &slot.salt, iterations);
        let dek = aead_decrypt(&kek, &slot.nonce, &slot.wrapped_dek, &slot.tag, KEY_SLOT_AAD)
            .map_err(|_| DomainError::Vault("恢复密钥不正确。".into()))?;
        if dek.len() != DEK_SIZE {
            return Err(DomainError::Vault("恢复密钥不正确。".into()).into());
        }
        guard.dek = Some(dek);
        guard.status = VaultStatus::Unlocked;
        Ok(())
    }

    pub fn set_password(&self, profile_id: &Uuid, password: &str) -> Result<(), StorageError> {
        let dek = self.require_unlocked_dek()?;
        let mut nonce = [0u8; NONCE_SIZE];
        rand::thread_rng().fill_bytes(&mut nonce);
        let aad = credential_aad(profile_id);
        let (cipher, tag) = aead_encrypt(&dek, &nonce, password.as_bytes(), aad.as_bytes())?;

        let conn = self.factory.open()?;
        let db_id = format_db_uuid(profile_id);
        let changed = conn.execute(
            "UPDATE CredentialProfiles SET Ciphertext=?1, Nonce=?2, Tag=?3, CryptoVersion=?4, UpdatedAt=?5 WHERE Id=?6 COLLATE NOCASE;",
            rusqlite::params![cipher, &nonce[..], tag, CRYPTO_VERSION, Utc::now().to_rfc3339(), db_id],
        )?;
        if changed != 1 {
            return Err(DomainError::Vault("凭据档案不存在，无法保存密码。".into()).into());
        }
        Ok(())
    }

    pub fn clear_password(&self, profile_id: &Uuid) -> Result<(), StorageError> {
        let conn = self.factory.open()?;
        let db_id = format_db_uuid(profile_id);
        let changed = conn.execute(
            "UPDATE CredentialProfiles SET Ciphertext=NULL, Nonce=NULL, Tag=NULL, UpdatedAt=?1 WHERE Id=?2 COLLATE NOCASE;",
            rusqlite::params![Utc::now().to_rfc3339(), db_id],
        )?;
        if changed != 1 {
            return Err(DomainError::Vault("凭据档案不存在。".into()).into());
        }
        Ok(())
    }

    pub fn try_get_password(&self, profile_id: &Uuid) -> Result<Option<Zeroizing<String>>, StorageError> {
        let conn = self.factory.open()?;
        let db_id = format_db_uuid(profile_id);
        let row: Option<EncryptedTriple> = conn
            .query_row(
                "SELECT Ciphertext, Nonce, Tag FROM CredentialProfiles WHERE Id=?1 COLLATE NOCASE;",
                [db_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let Some((Some(cipher), Some(nonce), Some(tag))) = row else {
            return Ok(None);
        };
        let dek = self.require_unlocked_dek()?;
        let aad = credential_aad(profile_id);
        match aead_decrypt(&dek, &nonce, &cipher, &tag, aad.as_bytes()) {
            Ok(plain) => {
                let s = String::from_utf8(plain.to_vec()).ok().map(Zeroizing::new);
                Ok(s)
            }
            // 红线 #7：AAD 不匹配（密文挪用）或数据损坏按无密码处理，不崩溃
            Err(_) => Ok(None),
        }
    }

    /// 加密存储 KRP 自建中继 Access Key（复用同一 DEK + 独立 AAD 命名空间，绝不明文落盘）。
    pub fn set_relay_access_key(&self, relay_id: &Uuid, access_key: &str) -> Result<(), StorageError> {
        let dek = self.require_unlocked_dek()?;
        let mut nonce = [0u8; NONCE_SIZE];
        rand::thread_rng().fill_bytes(&mut nonce);
        let aad = format!("deskhub-relay-key|v1|{}", format_aad_uuid(relay_id));
        let (cipher, tag) = aead_encrypt(&dek, &nonce, access_key.as_bytes(), aad.as_bytes())?;
        let conn = self.factory.open()?;
        let db_id = format_db_uuid(relay_id);
        conn.execute(
            "UPDATE SelfHostedRelays SET AccessKeyCiphertext=?1, AccessKeyNonce=?2, AccessKeyTag=?3, UpdatedAt=?4 WHERE Id=?5 COLLATE NOCASE;",
            rusqlite::params![cipher, &nonce[..], tag, Utc::now().to_rfc3339(), db_id],
        )?;
        Ok(())
    }

    pub fn try_get_relay_access_key(&self, relay_id: &Uuid) -> Result<Option<Zeroizing<String>>, StorageError> {
        let conn = self.factory.open()?;
        let db_id = format_db_uuid(relay_id);
        let row: Option<EncryptedTriple> = conn
            .query_row(
                "SELECT AccessKeyCiphertext, AccessKeyNonce, AccessKeyTag FROM SelfHostedRelays WHERE Id=?1 COLLATE NOCASE;",
                [db_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((Some(cipher), Some(nonce), Some(tag))) = row else {
            return Ok(None);
        };
        let dek = self.require_unlocked_dek()?;
        let aad = format!("deskhub-relay-key|v1|{}", format_aad_uuid(relay_id));
        match aead_decrypt(&dek, &nonce, &cipher, &tag, aad.as_bytes()) {
            Ok(plain) => Ok(String::from_utf8(plain.to_vec()).ok().map(Zeroizing::new)),
            Err(_) => Ok(None),
        }
    }

    fn require_unlocked_dek(&self) -> Result<Zeroizing<Vec<u8>>, StorageError> {
        let mut guard = self.state.lock();
        if guard.status == VaultStatus::Unlocked
            && let Some(dek) = &guard.dek {
                return Ok(dek.clone());
            }
        if load_slot(&self.factory, SLOT_TYPE_MASTER)?.is_some() {
            return Err(DomainError::Vault("凭据库未解锁，请先输入主密码解锁。".into()).into());
        }
        if let Some(dpapi_slot) = load_slot(&self.factory, SLOT_TYPE_DPAPI)? {
            let dek = unwrap_dpapi_dek(&dpapi_slot)?;
            guard.dek = Some(dek.clone());
            guard.status = VaultStatus::Unlocked;
            return Ok(dek);
        }

        // 默认模式：自动以 DPAPI 初始化
        let mut raw = vec![0u8; DEK_SIZE];
        rand::thread_rng().fill_bytes(&mut raw);
        let dek = Zeroizing::new(raw);
        let protected = deskhub_win32::dpapi_protect_current_user(&dek, Some(DPAPI_ENTROPY))
            .map_err(|e| DomainError::Vault(e.to_string()))?;
        insert_slot(&self.factory, SLOT_TYPE_DPAPI, &protected, &[], &[], &[])?;
        guard.dek = Some(dek.clone());
        guard.status = VaultStatus::Unlocked;
        Ok(dek)
    }
}

fn credential_aad(profile_id: &Uuid) -> String {
    format!("deskhub-credential|v{CRYPTO_VERSION}|{}", format_aad_uuid(profile_id))
}

fn unwrap_dpapi_dek(slot: &KeySlotRow) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    let raw = deskhub_win32::dpapi_unprotect(&slot.wrapped_dek, Some(DPAPI_ENTROPY), false)
        .map_err(|_| DomainError::Vault("无法使用当前 Windows 用户解锁凭据库。".into()))?;
    Ok(Zeroizing::new(raw))
}

fn derive_kek(password: &str, salt: &[u8], iterations: u32) -> Zeroizing<Vec<u8>> {
    let mut out = vec![0u8; DEK_SIZE];
    pbkdf2::pbkdf2::<Hmac<Sha256>>(password.as_bytes(), salt, iterations, &mut out)
        .expect("HMAC-SHA256 PBKDF2 output length is valid");
    Zeroizing::new(out)
}

fn aead_encrypt(
    key: &[u8],
    nonce: &[u8],
    plain: &[u8],
    aad: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), StorageError> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| DomainError::Vault("无效的 AES-256 密钥长度。".into()))?;
    let combined = cipher
        .encrypt(Nonce::from_slice(nonce), Payload { msg: plain, aad })
        .map_err(|_| DomainError::Vault("AES-256-GCM 加密失败。".into()))?;
    let split = combined.len() - TAG_SIZE;
    Ok((combined[..split].to_vec(), combined[split..].to_vec()))
}

fn aead_decrypt(
    key: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
    tag: &[u8],
    aad: &[u8],
) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    if nonce.len() != NONCE_SIZE || tag.len() != TAG_SIZE {
        return Err(DomainError::Vault("密文元信息长度非法。".into()).into());
    }
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|_| DomainError::Vault("无效的 AES-256 密钥长度。".into()))?;
    let mut combined = Vec::with_capacity(ciphertext.len() + tag.len());
    combined.extend_from_slice(ciphertext);
    combined.extend_from_slice(tag);
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: &combined, aad })
        .map_err(|_| DomainError::Vault("AES-256-GCM 校验失败。".into()))?;
    Ok(Zeroizing::new(plain))
}

fn recovery_salt() -> Vec<u8> {
    Sha256::digest(RECOVERY_SALT_INPUT).to_vec()
}

fn format_base32_groups(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut encoded = String::with_capacity(52);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &b in bytes {
        buffer = (buffer << 8) | (b as u32);
        bits += 8;
        while bits >= 5 {
            let idx = ((buffer >> (bits - 5)) & 31) as usize;
            encoded.push(ALPHABET[idx] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 31) as usize;
        encoded.push(ALPHABET[idx] as char);
    }
    encoded
        .as_bytes()
        .chunks(7)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("-")
}

fn read_iterations(kdf_params_json: &str) -> u32 {
    serde_json::from_str::<serde_json::Value>(kdf_params_json)
        .ok()
        .and_then(|v| v.get("iterations")?.as_u64())
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(PBKDF2_ITERATIONS)
}

fn kdf_params_json() -> String {
    serde_json::json!({ "iterations": PBKDF2_ITERATIONS }).to_string()
}

fn load_slot(factory: &SqliteConnectionFactory, slot_type: &str) -> Result<Option<KeySlotRow>, StorageError> {
    let conn = factory.open()?;
    let row = conn
        .query_row(
            "SELECT Id, WrappedDek, Salt, Nonce, Tag, KdfParamsJson FROM KeySlots WHERE SlotType=?1 LIMIT 1;",
            [slot_type],
            |r| {
                Ok(KeySlotRow {
                    id: r.get(0)?,
                    wrapped_dek: r.get(1)?,
                    salt: r.get(2)?,
                    nonce: r.get(3)?,
                    tag: r.get(4)?,
                    kdf_params_json: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn insert_slot(
    factory: &SqliteConnectionFactory,
    slot_type: &str,
    wrapped_dek: &[u8],
    salt: &[u8],
    nonce: &[u8],
    tag: &[u8],
) -> Result<(), StorageError> {
    let conn = factory.open()?;
    conn.execute(
        "INSERT INTO KeySlots(Id, SlotType, WrappedDek, Salt, Nonce, Tag, KdfName, KdfParamsJson, CryptoVersion) VALUES(?1,?2,?3,?4,?5,?6,'PBKDF2-SHA256',?7,?8);",
        rusqlite::params![
            format_db_uuid(&Uuid::new_v4()),
            slot_type,
            wrapped_dek,
            salt,
            nonce,
            tag,
            kdf_params_json(),
            CRYPTO_VERSION
        ],
    )?;
    Ok(())
}

fn update_slot(
    factory: &SqliteConnectionFactory,
    id: &str,
    wrapped_dek: &[u8],
    salt: &[u8],
    nonce: &[u8],
    tag: &[u8],
) -> Result<(), StorageError> {
    let conn = factory.open()?;
    conn.execute(
        "UPDATE KeySlots SET WrappedDek=?1, Salt=?2, Nonce=?3, Tag=?4, KdfName='PBKDF2-SHA256', KdfParamsJson=?5, CryptoVersion=?6 WHERE Id=?7 COLLATE NOCASE;",
        rusqlite::params![wrapped_dek, salt, nonce, tag, kdf_params_json(), CRYPTO_VERSION, id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DatabaseOptions, SchemaMigrator};

    #[test]
    fn dpapi_master_recovery_roundtrip_and_aad_isolation() {
        let dir = std::env::temp_dir().join(format!("deskhub-vault-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("deskhub.db");
        let factory = SqliteConnectionFactory::new(DatabaseOptions::resolve(Some(&db))).unwrap();
        SchemaMigrator::new(factory.clone()).migrate().unwrap();

        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();
        {
            let conn = factory.open().unwrap();
            let now = Utc::now().to_rfc3339();
            for (id, name) in [(p1, "p1"), (p2, "p2")] {
                conn.execute(
                    "INSERT INTO CredentialProfiles(Id, Name, Username, CreatedAt, UpdatedAt) VALUES(?1,?2,'admin',?3,?3);",
                    rusqlite::params![format_db_uuid(&id), name, now],
                ).unwrap();
            }
        }

        let vault = CredentialVault::new(factory.clone()).unwrap();
        vault.set_password(&p1, "TopSecret#2026").unwrap();
        assert_eq!(vault.try_get_password(&p1).unwrap().unwrap().as_str(), "TopSecret#2026");

        // 切主密码保留原密码
        vault.initialize_master_password("MasterPass!123").unwrap();
        let recovery = vault.generate_recovery_key().unwrap();
        vault.lock().unwrap();
        assert!(!vault.is_unlocked());

        vault.unlock("MasterPass!123").unwrap();
        assert_eq!(vault.try_get_password(&p1).unwrap().unwrap().as_str(), "TopSecret#2026");

        // 恢复密钥解锁 + 重新生成恢复密钥后盐同步更新且旧密钥失效
        vault.lock().unwrap();
        vault.unlock_with_recovery_key(&recovery).unwrap();
        assert_eq!(vault.try_get_password(&p1).unwrap().unwrap().as_str(), "TopSecret#2026");

        let recovery2 = vault.generate_recovery_key().unwrap();
        assert_ne!(recovery, recovery2);
        vault.lock().unwrap();
        // 锁定态对无密文凭据（如无密码私钥登录）应返回 Ok(None) 而非报错
        assert!(vault.try_get_password(&p2).unwrap().is_none());
        // 旧恢复密钥失效，新恢复密钥可正常解锁
        assert!(vault.unlock_with_recovery_key(&recovery).is_err());
        vault.unlock_with_recovery_key(&recovery2).unwrap();
        assert_eq!(vault.try_get_password(&p1).unwrap().unwrap().as_str(), "TopSecret#2026");

        // AAD 挪用密文防护（红线 #7）
        {
            let conn = factory.open().unwrap();
            conn.execute(
                "UPDATE CredentialProfiles SET Ciphertext=(SELECT Ciphertext FROM CredentialProfiles WHERE Id=?1), Nonce=(SELECT Nonce FROM CredentialProfiles WHERE Id=?1), Tag=(SELECT Tag FROM CredentialProfiles WHERE Id=?1) WHERE Id=?2;",
                rusqlite::params![format_db_uuid(&p1), format_db_uuid(&p2)],
            ).unwrap();
        }
        assert!(vault.try_get_password(&p2).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
