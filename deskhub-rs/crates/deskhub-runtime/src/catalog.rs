//! 目录树构建（含红线 #3 孤儿分组保护）、凭据继承链解析与异步 TCP 端口在线探测。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use deskhub_domain::{
    CredentialProfile, GatewayProfile, GroupSettings, KrpKnownHost, SelfHostedRelay, Server,
    ServerGroup, SmartGroup, SmartRuleSet, SshKnownHost, VaultStatus,
};
use deskhub_storage::{
    CredentialProfileRepository, GatewayProfileRepository, KnownHostRepository,
    KrpKnownHostRepository, RecentConnection, SelfHostedRelayRepository, ServerGroupRepository,
    ServerRepository, SettingsRepository, SmartGroupRepository, SqliteConnectionFactory,
    StorageError, VirtualGroupRepository,
};
use parking_lot::Mutex;
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSnapshot {
    pub groups: Vec<ServerGroup>,
    pub servers: Vec<Server>,
    pub credentials: Vec<CredentialProfile>,
    pub gateways: Vec<GatewayProfile>,
    pub relays: Vec<SelfHostedRelay>,
    pub smart_groups: Vec<SmartGroup>,
    pub favorites: Vec<Uuid>,
    pub recents: Vec<RecentConnection>,
    pub known_hosts: Vec<SshKnownHost>,
    pub krp_known_hosts: Vec<KrpKnownHost>,
    pub smart_group_matches: HashMap<Uuid, Vec<Uuid>>,
    pub vault_status: VaultStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedCredential {
    pub profile: CredentialProfile,
    /// 生效来源说明（例如 `"服务器自身"` / `"继承自组「生产」"` / `"全局默认"`）。
    pub source_label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortProbeResult {
    pub host: String,
    pub port: u16,
    pub reachable: bool,
    pub latency_ms: Option<u64>,
}

pub struct CatalogService {
    factory: SqliteConnectionFactory,
    probe_cache: Mutex<HashMap<(String, u16), (Instant, PortProbeResult)>>,
}

impl CatalogService {
    pub fn new(factory: SqliteConnectionFactory) -> Self {
        Self {
            factory,
            probe_cache: Mutex::new(HashMap::new()),
        }
    }

    /// 加载完整目录快照，并对父分组丢失的孤儿组自动归根保护（红线 #3）。
    pub fn load_snapshot(&self) -> Result<CatalogSnapshot, StorageError> {
        self.load_snapshot_with_vault_status(VaultStatus::Unlocked)
    }

    pub fn load_snapshot_with_vault_status(
        &self,
        vault_status: VaultStatus,
    ) -> Result<CatalogSnapshot, StorageError> {
        let mut groups = ServerGroupRepository::new(self.factory.clone()).get_all()?;
        let valid_ids: HashSet<Uuid> = groups.iter().map(|g| g.id).collect();
        for g in &mut groups {
            if let Some(pid) = g.parent_id
                && (!valid_ids.contains(&pid) || pid == g.id)
            {
                g.parent_id = None; // 红线 #3：孤儿组不静默隐藏，降级挂到根级展示
            }
        }
        // 多节点环检测破环保护（例如 A -> B -> A）：将环内节点归根，避免前端树递归无限循环
        let mut parent_map: HashMap<Uuid, Option<Uuid>> =
            groups.iter().map(|g| (g.id, g.parent_id)).collect();
        for g in &mut groups {
            let mut visited = HashSet::new();
            visited.insert(g.id);
            let mut cursor = g.parent_id;
            while let Some(pid) = cursor {
                if !visited.insert(pid) {
                    g.parent_id = None;
                    parent_map.insert(g.id, None);
                    break;
                }
                cursor = parent_map.get(&pid).copied().flatten();
            }
        }

        let servers = ServerRepository::new(self.factory.clone()).get_all()?;
        let credentials = CredentialProfileRepository::new(self.factory.clone()).get_all()?;
        let gateways = GatewayProfileRepository::new(self.factory.clone()).get_all()?;
        let relays = SelfHostedRelayRepository::new(self.factory.clone()).get_all()?;
        let smart_groups = SmartGroupRepository::new(self.factory.clone()).get_all()?;
        let vg = VirtualGroupRepository::new(self.factory.clone());
        let favorites = vg.list_favorites()?;
        let recents = vg.list_recent(30)?;
        let known_hosts = KnownHostRepository::new(self.factory.clone()).get_all()?;
        let krp_known_hosts = KrpKnownHostRepository::new(self.factory.clone()).get_all()?;

        let mut smart_group_matches = HashMap::new();
        for sg in &smart_groups {
            let rules = SmartRuleSet::parse(Some(&sg.rule_json));
            let matched: Vec<Uuid> = servers
                .iter()
                .filter(|s| rules.matches_server(s))
                .map(|s| s.id)
                .collect();
            smart_group_matches.insert(sg.id, matched);
        }

        Ok(CatalogSnapshot {
            groups,
            servers,
            credentials,
            gateways,
            relays,
            smart_groups,
            favorites,
            recents,
            known_hosts,
            krp_known_hosts,
            smart_group_matches,
            vault_status,
        })
    }

    /// 凭据继承链解析：服务器 → 所在分组 → 逐级父分组 → 全局默认。
    pub fn resolve_credential(&self, server_id: &Uuid) -> Result<Option<ResolvedCredential>, StorageError> {
        let servers = ServerRepository::new(self.factory.clone()).get_all()?;
        let Some(server) = servers.into_iter().find(|s| s.id == *server_id) else {
            return Ok(None);
        };
        let groups: HashMap<Uuid, ServerGroup> = ServerGroupRepository::new(self.factory.clone())
            .get_all()?
            .into_iter()
            .map(|g| (g.id, g))
            .collect();
        let creds: HashMap<Uuid, CredentialProfile> =
            CredentialProfileRepository::new(self.factory.clone())
                .get_all()?
                .into_iter()
                .map(|c| (c.id, c))
                .collect();

        if let Some(cid) = server.credential_profile_id
            && let Some(p) = creds.get(&cid) {
                return Ok(Some(ResolvedCredential {
                    profile: p.clone(),
                    source_label: "服务器自身".into(),
                }));
            }

        let mut visited = HashSet::new();
        let mut cursor = Some(server.group_id);
        while let Some(gid) = cursor {
            if !visited.insert(gid) {
                break; // 防环保护
            }
            let Some(group) = groups.get(&gid) else { break };
            let gs = GroupSettings::parse(group.settings_json.as_deref());
            if let Some(cid) = gs.credential_profile_id
                && let Some(p) = creds.get(&cid) {
                    return Ok(Some(ResolvedCredential {
                        profile: p.clone(),
                        source_label: format!("继承自组「{}」", group.name),
                    }));
                }
            cursor = group.parent_id;
        }

        let settings = SettingsRepository::new(self.factory.clone());
        if let Some(raw) = settings.get_app_setting("credentials.defaultProfileId")?
            && let Ok(cid) = Uuid::parse_str(raw.trim().trim_matches('"'))
                && let Some(p) = creds.get(&cid) {
                    return Ok(Some(ResolvedCredential {
                        profile: p.clone(),
                        source_label: "全局默认".into(),
                    }));
                }

        Ok(None)
    }

    /// 后台异步 TCP 端口在线探测（1.5s 超时、30s 缓存，绝不卡界面）。
    pub async fn probe_port(&self, host: &str, port: u16) -> PortProbeResult {
        let key = (host.to_ascii_lowercase(), port);
        {
            let cache = self.probe_cache.lock();
            if let Some((at, cached)) = cache.get(&key)
                && at.elapsed() < Duration::from_secs(30) {
                    return cached.clone();
                }
        }

        let start = Instant::now();
        let res = match tokio::time::timeout(
            Duration::from_millis(1500),
            tokio::net::TcpStream::connect((host, port)),
        )
        .await
        {
            Ok(Ok(_stream)) => PortProbeResult {
                host: host.to_string(),
                port,
                reachable: true,
                latency_ms: Some(start.elapsed().as_millis() as u64),
            },
            _ => PortProbeResult {
                host: host.to_string(),
                port,
                reachable: false,
                latency_ms: None,
            },
        };

        self.probe_cache.lock().insert(key, (Instant::now(), res.clone()));
        res
    }
}
