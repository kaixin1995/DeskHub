//! Persistent configuration, identity keypair, and channel-bound PIN verification for `deskhub-agent`.

use std::path::{Path, PathBuf};

use kuku_proto::{DEFAULT_KRP_PORT, derive_peer_code, format_peer_code};
use kuku_remote::{HostIdentityKeypair, ed25519_pubkey_fingerprint};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use uuid::Uuid;

pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SYSTEM_DATA_DIR: &str = r"C:\ProgramData\DeskHubAgent";

fn default_true() -> bool {
    true
}

fn default_port() -> u16 {
    DEFAULT_KRP_PORT
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfig {
    pub device_id: String,
    pub device_name: String,
    #[serde(default = "default_port")]
    pub listen_port: u16,
    pub security_pin: String,
    #[serde(default = "default_true")]
    pub lan_discovery: bool,
    #[serde(default)]
    pub lan_only_mode: bool,
    #[serde(default)]
    pub relay_enabled: bool,
    #[serde(default)]
    pub relay_ws_url: String,
    #[serde(default)]
    pub relay_access_key: String,
    #[serde(default)]
    pub relay_pubkey_hex: String,
    #[serde(default = "default_true")]
    pub enable_audio: bool,
    #[serde(default = "default_true")]
    pub auto_virtual_display_on_headless: bool,
    #[serde(default)]
    pub start_minimized: bool,
}

impl AgentConfig {
    pub fn generate_default() -> Self {
        let host_name = std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Windows-Host".to_owned());
        Self {
            device_id: Uuid::new_v4().to_string(),
            device_name: host_name,
            listen_port: DEFAULT_KRP_PORT,
            security_pin: generate_random_pin(8),
            lan_discovery: true,
            lan_only_mode: false,
            relay_enabled: false,
            relay_ws_url: String::new(),
            relay_access_key: String::new(),
            relay_pubkey_hex: String::new(),
            enable_audio: true,
            auto_virtual_display_on_headless: true,
            start_minimized: false,
        }
    }

    pub fn peer_code(&self) -> String {
        derive_peer_code(&self.device_id)
    }

    pub fn formatted_peer_code(&self) -> String {
        format_peer_code(&self.peer_code())
    }

    pub fn verify_plain_pin(&self, supplied: Option<&str>) -> bool {
        let expected = self.security_pin.trim();
        if expected.is_empty() {
            return false;
        }
        let got = supplied.map(str::trim).unwrap_or("");
        got.len() == expected.len() && bool::from(got.as_bytes().ct_eq(expected.as_bytes()))
    }

    pub fn verify_channel_bound_pin(&self, transcript_id: &[u8; 32], proof: &str) -> bool {
        let expected = self.security_pin.trim();
        if expected.is_empty() {
            return false;
        }
        kuku_remote::verify_exact_pin_channel_binding(transcript_id, proof, expected)
    }

    pub fn has_valid_relay_config(&self) -> bool {
        self.relay_enabled
            && !self.relay_ws_url.trim().is_empty()
            && self.relay_access_key.trim().len() >= kuku_proto::MIN_SELF_HOSTED_ACCESS_KEY_LEN
    }
}

pub fn generate_random_pin(len: usize) -> String {
    // Unambiguous uppercase + digits alphabet (omits 0/O/1/I/L for easy reading).
    const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";
    let mut raw = vec![0u8; len];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    raw.into_iter()
        .map(|b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect()
}

pub fn resolve_data_dir(explicit: Option<&Path>, system_mode: bool) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if system_mode {
        return PathBuf::from(SYSTEM_DATA_DIR);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        // 支持把 deskhub-agent.json 直接放在 exe 同级目录的纯配置文件用法
        if parent.join("deskhub-agent.json").is_file() {
            return parent.to_path_buf();
        }
        let portable = parent.join("data-agent");
        if std::fs::create_dir_all(&portable).is_ok() {
            return portable;
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("DeskHubAgent");
    }
    PathBuf::from("./data-agent")
}

pub fn config_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("deskhub-agent.json")
}

pub fn load_or_init_config(data_dir: &Path) -> Result<AgentConfig, String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("无法创建配置目录 {}: {e}", data_dir.display()))?;
    let cfg_path = data_dir.join("deskhub-agent.json");
    if let Ok(raw) = std::fs::read_to_string(&cfg_path)
        && let Ok(mut parsed) = serde_json::from_str::<AgentConfig>(&raw)
    {
        if parsed.device_id.trim().is_empty() {
            parsed.device_id = Uuid::new_v4().to_string();
        }
        if parsed.device_name.trim().is_empty() {
            parsed.device_name = AgentConfig::generate_default().device_name;
        }
        if parsed.listen_port == 0 {
            parsed.listen_port = DEFAULT_KRP_PORT;
        }
        if parsed.security_pin.trim().is_empty() {
            parsed.security_pin = generate_random_pin(8);
        }
        return Ok(parsed);
    }
    let cfg = AgentConfig::generate_default();
    save_config(data_dir, &cfg)?;
    Ok(cfg)
}

pub fn save_config(data_dir: &Path, cfg: &AgentConfig) -> Result<(), String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| format!("无法创建配置目录 {}: {e}", data_dir.display()))?;
    let cfg_path = data_dir.join("deskhub-agent.json");
    let tmp_path = data_dir.join(format!(".deskhub-agent.json.tmp.{}", Uuid::new_v4().simple()));
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("序列化配置失败: {e}"))?;
    std::fs::write(&tmp_path, json)
        .map_err(|e| format!("写入临时配置文件失败: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp_path, &cfg_path) {
        let _ = std::fs::copy(&tmp_path, &cfg_path)
            .map_err(|ce| format!("保存配置文件失败: {e}; copy: {ce}"))?;
        let _ = std::fs::remove_file(&tmp_path);
    }
    Ok(())
}

pub fn load_or_create_identity(data_dir: &Path) -> Result<(HostIdentityKeypair, String), String> {
    let kp = HostIdentityKeypair::load_or_generate(data_dir)?;
    let fp = ed25519_pubkey_fingerprint(&kp.pubkey_hex());
    Ok((kp, fp))
}

/// Copies user config + Ed25519 identity into `C:\ProgramData\DeskHubAgent` so Windows Service
/// mode preserves the exact same 9-digit Peer ID, password, relay config, and Ed25519 fingerprint.
pub fn sync_profile_to_system_dir(src_dir: &Path) -> Result<PathBuf, String> {
    let dst = PathBuf::from(SYSTEM_DATA_DIR);
    if src_dir == dst {
        return Ok(dst);
    }
    std::fs::create_dir_all(&dst)
        .map_err(|e| format!("无法创建系统服务数据目录 {}: {e}", dst.display()))?;
    for fname in ["deskhub-agent.json", "host_ed25519.key"] {
        let from = src_dir.join(fname);
        if from.is_file() {
            std::fs::copy(&from, dst.join(fname))
                .map_err(|e| format!("同步 {fname} 到系统服务目录失败: {e}"))?;
        }
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_persists_and_verifies_channel_bound_pin() {
        let dir = std::env::temp_dir().join(format!("deskhub-agent-cfg-{}", Uuid::new_v4()));
        let cfg = load_or_init_config(&dir).expect("init config");
        assert_eq!(cfg.listen_port, DEFAULT_KRP_PORT);
        assert_eq!(cfg.security_pin.len(), 8);
        assert_eq!(cfg.peer_code().len(), 9);
        assert!(cfg.verify_plain_pin(Some(&cfg.security_pin)));
        assert!(!cfg.verify_plain_pin(Some("WRONG")));

        let tid = [0x42u8; 32];
        let proof = kuku_remote::compute_pin_channel_binding(&tid, &cfg.security_pin);
        assert!(cfg.verify_channel_bound_pin(&tid, &proof));
        assert!(!cfg.verify_channel_bound_pin(&tid, "bad-proof"));

        let reloaded = load_or_init_config(&dir).expect("reload config");
        assert_eq!(reloaded.device_id, cfg.device_id);
        assert_eq!(reloaded.security_pin, cfg.security_pin);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
