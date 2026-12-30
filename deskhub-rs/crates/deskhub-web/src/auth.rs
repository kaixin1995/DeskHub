//! Web 工作台认证、PBKDF2 密码哈希、会话管理与防暴力破解限流。
//! - 密码哈希格式：`pbkdf2$100000$<32位hex盐>$<64位hex派生密钥>`（明文密码绝不落库、绝不打日志）；
//! - 会话令牌：32 字节 CSPRNG 随机值，支持 `HttpOnly` Cookie 与 `Bearer` 双通道，可随时一键全员踢下线；
//! - 暴力破解防护：按客户端 IP 计数，连续失败 5 次触发 30s -> 120s -> 600s 指数冷却。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use sha2::Sha256;

pub const SESSION_COOKIE_NAME: &str = "deskhub_web_session";
const PBKDF2_ITERATIONS: u32 = 100_000;
const SESSION_IDLE_TTL: Duration = Duration::from_secs(12 * 3600);
const SESSION_MAX_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_ACTIVE_SESSIONS: usize = 64;

#[derive(Debug, Clone)]
pub struct WebSessionRecord {
    pub token: String,
    pub client_ip: String,
    pub user_agent: String,
    pub created_at: Instant,
    pub last_seen_at: Instant,
}

#[derive(Debug, Clone)]
struct RateLimitEntry {
    failures: u32,
    locked_until: Option<Instant>,
    last_attempt: Instant,
}

#[derive(Default)]
pub struct WebAuthStore {
    password_hash: Mutex<Option<String>>,
    sessions: Mutex<HashMap<String, WebSessionRecord>>,
    rate_limits: Mutex<HashMap<String, RateLimitEntry>>,
}

impl WebAuthStore {
    pub fn new(initial_hash: Option<String>) -> Self {
        Self {
            password_hash: Mutex::new(initial_hash.filter(|s| !s.trim().is_empty())),
            sessions: Mutex::new(HashMap::new()),
            rate_limits: Mutex::new(HashMap::new()),
        }
    }

    pub fn has_password(&self) -> bool {
        self.password_hash
            .lock()
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn set_password_hash(&self, hash: String) {
        *self.password_hash.lock() = Some(hash);
    }

    /// 检查给定 IP 当前是否处于防爆破锁定中，若是则返回剩余秒数。
    pub fn check_rate_limit(&self, client_ip: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut map = self.rate_limits.lock();
        map.retain(|_, v| now.duration_since(v.last_attempt) < Duration::from_secs(3600));
        if let Some(entry) = map.get(client_ip)
            && let Some(until) = entry.locked_until
            && until > now
        {
            return Err(until.duration_since(now).as_secs().max(1));
        }
        Ok(())
    }

    /// 校验明文访问密码并在通过时签发新的随机 32B 会话令牌。
    pub fn login(
        &self,
        password: &str,
        client_ip: &str,
        user_agent: &str,
    ) -> Result<String, LoginError> {
        if let Err(wait_secs) = self.check_rate_limit(client_ip) {
            return Err(LoginError::RateLimited(wait_secs));
        }
        let stored_hash = self
            .password_hash
            .lock()
            .clone()
            .ok_or(LoginError::PasswordNotConfigured)?;
        if !verify_password_hash(password, &stored_hash) {
            let lockout = self.record_failure(client_ip);
            return Err(LoginError::InvalidPassword {
                lockout_secs: lockout,
            });
        }
        self.rate_limits.lock().remove(client_ip);
        Ok(self.issue_session(client_ip, user_agent))
    }

    fn record_failure(&self, client_ip: &str) -> Option<u64> {
        let now = Instant::now();
        let mut map = self.rate_limits.lock();
        let entry = map
            .entry(client_ip.to_owned())
            .or_insert_with(|| RateLimitEntry {
                failures: 0,
                locked_until: None,
                last_attempt: now,
            });
        entry.failures = entry.failures.saturating_add(1);
        entry.last_attempt = now;
        let lock_secs = if entry.failures >= 15 {
            Some(600u64)
        } else if entry.failures >= 10 {
            Some(120u64)
        } else if entry.failures >= 5 {
            Some(30u64)
        } else {
            None
        };
        if let Some(secs) = lock_secs {
            entry.locked_until = Some(now + Duration::from_secs(secs));
        }
        lock_secs
    }

    fn issue_session(&self, client_ip: &str, user_agent: &str) -> String {
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let token = hex_encode(&raw);
        let now = Instant::now();
        let mut map = self.sessions.lock();
        prune_expired_sessions(&mut map, now);
        if map.len() >= MAX_ACTIVE_SESSIONS
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, rec)| rec.last_seen_at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            token.clone(),
            WebSessionRecord {
                token: token.clone(),
                client_ip: client_ip.to_owned(),
                user_agent: user_agent.chars().take(160).collect(),
                created_at: now,
                last_seen_at: now,
            },
        );
        token
    }

    pub fn validate_session(&self, token: &str) -> bool {
        let trimmed = token.trim();
        if trimmed.len() != 64 {
            return false;
        }
        let now = Instant::now();
        let mut map = self.sessions.lock();
        let Some(rec) = map.get_mut(trimmed) else {
            return false;
        };
        if now.duration_since(rec.last_seen_at) > SESSION_IDLE_TTL
            || now.duration_since(rec.created_at) > SESSION_MAX_TTL
        {
            map.remove(trimmed);
            return false;
        }
        rec.last_seen_at = now;
        true
    }

    pub fn revoke_session(&self, token: &str) {
        self.sessions.lock().remove(token.trim());
    }

    pub fn revoke_all_sessions(&self) -> usize {
        let mut map = self.sessions.lock();
        let n = map.len();
        map.clear();
        n
    }

    pub fn active_session_count(&self) -> usize {
        let now = Instant::now();
        let mut map = self.sessions.lock();
        prune_expired_sessions(&mut map, now);
        map.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    PasswordNotConfigured,
    RateLimited(u64),
    InvalidPassword { lockout_secs: Option<u64> },
}

fn prune_expired_sessions(map: &mut HashMap<String, WebSessionRecord>, now: Instant) {
    map.retain(|_, rec| {
        now.duration_since(rec.last_seen_at) <= SESSION_IDLE_TTL
            && now.duration_since(rec.created_at) <= SESSION_MAX_TTL
    });
}

/// 生成 PBKDF2-HMAC-SHA256 密码哈希（100,000 轮 + 16 字节随机盐）。
pub fn hash_password(password: &str) -> Result<String, String> {
    let trimmed = password.trim();
    if trimmed.len() < 6 {
        return Err("Web 访问密码长度至少需要 6 个字符。".into());
    }
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    let mut dk = [0u8; 32];
    pbkdf2_hmac::<Sha256>(trimmed.as_bytes(), &salt, PBKDF2_ITERATIONS, &mut dk);
    Ok(format!(
        "pbkdf2${PBKDF2_ITERATIONS}${}${}",
        hex_encode(&salt),
        hex_encode(&dk)
    ))
}

/// 常量时间校验明文密码与 PBKDF2 哈希是否匹配。
pub fn verify_password_hash(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.trim().split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2" {
        return false;
    }
    let Ok(iters) = parts[1].parse::<u32>() else {
        return false;
    };
    if !(10_000..=1_000_000).contains(&iters) {
        return false;
    }
    let (Some(salt), Some(expected)) = (hex_decode(parts[2]), hex_decode(parts[3])) else {
        return false;
    };
    if salt.len() < 8 || expected.len() != 32 {
        return false;
    }
    let mut actual = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.trim().as_bytes(), &salt, iters, &mut actual);
    constant_time_eq(&actual, &expected)
}

/// 生成 16 位易抄写的高熵随机初始密码（供无头 `--web` 首次启动时自动保护服务）。
pub fn generate_random_password() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    raw.iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect()
}

pub fn extract_cookie_token(cookie_header: Option<&str>) -> Option<String> {
    let raw = cookie_header?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix(&format!("{SESSION_COOKIE_NAME}=")) {
            let v = val.trim();
            if !v.is_empty() {
                return Some(v.to_owned());
            }
        }
    }
    None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(TABLE[(b >> 4) as usize] as char);
        out.push(TABLE[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &[a, b] in bytes.as_chunks::<2>().0 {
        let hi = from_hex_nibble(a)?;
        let lo = from_hex_nibble(b)?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn from_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
