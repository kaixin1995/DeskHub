use std::collections::HashMap;
use std::path::Path;

use base64::Engine;
use deskhub_domain::{
    ConnectionProtocol, CredentialProfile, OsType, Server, ServerGroup, SshAuthType, VaultStatus,
};
use deskhub_storage::{
    CredentialProfileRepository, CredentialVault, ServerGroupRepository, ServerRepository,
    SqliteAuditLog, SqliteConnectionFactory, StorageError,
};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

const MAX_SUPPORTED_SCHEMA: i32 = 3;

#[derive(Debug, Error)]
pub enum RdgError {
    #[error("无法读取 RDG 文件：{0}")]
    Io(#[from] std::io::Error),
    #[error("RDG 解析错误：{0}")]
    Parse(String),
    #[error("存储错误：{0}")]
    Storage(#[from] StorageError),
}

#[derive(Debug, Clone)]
pub struct RdgServerNode {
    pub host: String,
    pub display_name: String,
    pub port: u16,
    pub comment: Option<String>,
    pub user_name: Option<String>,
    pub domain: Option<String>,
    pub profile_name: Option<String>,
    pub password_base64: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RdgGroupNode {
    pub name: String,
    pub groups: Vec<RdgGroupNode>,
    pub servers: Vec<RdgServerNode>,
}

#[derive(Debug, Clone)]
pub struct RdgFile {
    pub program_version: String,
    pub schema_version: i32,
    pub root: RdgGroupNode,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdgImportReport {
    pub groups_created: usize,
    pub servers_created: usize,
    pub passwords_imported: usize,
    pub passwords_undecryptable: usize,
    pub undecryptable_servers: Vec<String>,
    pub warnings: Vec<String>,
}

/// Windows DPAPI RDG 密码解密（依次尝试 CurrentUser → LocalMachine，兼容 RDCMan UTF-16LE 与 UTF-8 明文）。
pub fn try_decrypt_rdg_password(base64_ciphertext: &str) -> Option<String> {
    let compact: String = base64_ciphertext.chars().filter(|c| !c.is_whitespace()).collect();
    let cipher = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .ok()?;
    for local_machine in [false, true] {
        if let Ok(plain) = deskhub_win32::dpapi_unprotect(&cipher, None, local_machine) {
            if plain.is_empty() {
                return Some(String::new());
            }
            // Microsoft RDCMan 使用 .NET Encoding.Unicode（UTF-16LE）加密，ASCII 字符高字节为 0x00；
            // 若直接用 from_utf8 会带入内嵌 NUL 字节破坏 FreeRDP CString！
            if plain.len().is_multiple_of(2) && plain.contains(&0u8) {
                let units: Vec<u16> = plain
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                if let Ok(decoded) = String::from_utf16(&units) {
                    return Some(decoded.trim_end_matches('\0').to_string());
                }
            }
            if let Ok(text) = String::from_utf8(plain) {
                return Some(text.trim_end_matches('\0').to_string());
            }
        }
    }
    None
}

/// 轻量树结构用于解析 RDCMan `.rdg` XML。
#[derive(Debug)]
struct XmlNode {
    name: String,
    attrs: HashMap<String, String>,
    text: String,
    children: Vec<XmlNode>,
}

impl XmlNode {
    fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name == name)
    }
    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.name == name)
    }
    fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name)
            .map(|c| c.text.trim())
            .filter(|s| !s.is_empty())
    }
}

fn parse_xml_dom(xml: &str) -> Result<XmlNode, RdgError> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let mut attrs = HashMap::new();
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.local_name().as_ref()).into_owned();
                    let v = attr.unescape_value().map(|s| s.into_owned()).unwrap_or_default();
                    attrs.insert(k, v);
                }
                stack.push(XmlNode {
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Ok(Event::Empty(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let mut attrs = HashMap::new();
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.local_name().as_ref()).into_owned();
                    let v = attr.unescape_value().map(|s| s.into_owned()).unwrap_or_default();
                    attrs.insert(k, v);
                }
                let node = XmlNode {
                    name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(top) = stack.last_mut()
                    && let Ok(t) = e.unescape() {
                        top.text.push_str(&t);
                    }
            }
            Ok(Event::End(_)) => {
                if let Some(node) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        root = Some(node);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(RdgError::Parse(format!("XML 语法错误：{e}"))),
            _ => {}
        }
    }

    root.ok_or_else(|| RdgError::Parse("RDG 文件为空或格式无效。".into()))
}

pub fn parse_rdg_file(path: &Path) -> Result<RdgFile, RdgError> {
    let raw = std::fs::read_to_string(path)?;
    let root = parse_xml_dom(&raw)?;
    if root.name != "RDCMan" {
        return Err(RdgError::Parse("不是有效的 RDCMan .rdg 文件（缺少 RDCMan 根元素）。".into()));
    }
    let program_version = root
        .attrs
        .get("programVersion")
        .cloned()
        .unwrap_or_else(|| "(未知)".into());
    let schema_version = root
        .attrs
        .get("schemaVersion")
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1);
    if schema_version > MAX_SUPPORTED_SCHEMA {
        return Err(RdgError::Parse(format!(
            "RDG 结构版本 {schema_version} 高于本程序支持的 {MAX_SUPPORTED_SCHEMA}；为避免数据损坏已拒收。"
        )));
    }

    let mut warnings = Vec::new();
    let file = root
        .child("file")
        .ok_or_else(|| RdgError::Parse("RDG 文件缺少 file 节点。".into()))?;
    if file.child("logonCredentials").is_some() || file.child("credentialsProfiles").is_some() {
        warnings.push("文件级凭据继承或命名凭据档案暂不导入，请检查服务器凭据。".into());
    }

    let groups: Vec<_> = file
        .children_named("group")
        .map(|g| parse_group(g, &mut warnings))
        .collect();
    let servers: Vec<_> = file
        .children_named("server")
        .map(|s| parse_server(s, &mut warnings))
        .collect();

    if groups.is_empty() && servers.is_empty() {
        warnings.push("文件中没有找到任何分组。".into());
    }

    let root_name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("RDG导入")
        .to_string();

    Ok(RdgFile {
        program_version,
        schema_version,
        root: RdgGroupNode {
            name: root_name,
            groups,
            servers,
        },
        warnings,
    })
}

fn parse_group(node: &XmlNode, warnings: &mut Vec<String>) -> RdgGroupNode {
    let name = node
        .child("properties")
        .and_then(|p| p.child_text("name"))
        .unwrap_or("(未命名分组)")
        .to_string();
    if node.child("logonCredentials").is_some() || node.child("credentialsProfiles").is_some() {
        warnings.push(format!("分组“{name}”的凭据继承或命名凭据档案暂不导入，请检查服务器凭据。"));
    }
    let mut groups = Vec::new();
    let mut servers = Vec::new();
    for child in &node.children {
        match child.name.as_str() {
            "group" => groups.push(parse_group(child, warnings)),
            "server" => servers.push(parse_server(child, warnings)),
            "properties" | "credentialsProfiles" | "logonCredentials" => {}
            other => warnings.push(format!("分组“{name}”存在未知字段 <{other}>，已跳过。")),
        }
    }
    RdgGroupNode {
        name,
        groups,
        servers,
    }
}

fn parse_server(node: &XmlNode, warnings: &mut Vec<String>) -> RdgServerNode {
    let props = node.child("properties");
    let host = props
        .and_then(|p| p.child_text("name"))
        .or_else(|| node.child_text("name"))
        .unwrap_or("")
        .to_string();
    let display = props
        .and_then(|p| p.child_text("displayName"))
        .or_else(|| node.child_text("displayName"))
        .unwrap_or("")
        .to_string();
    let comment = props
        .and_then(|p| p.child_text("comment"))
        .or_else(|| node.child_text("comment"))
        .map(ToString::to_string);

    let cred = node.child("logonCredentials");
    let user_name = cred.and_then(|c| c.child_text("userName")).map(ToString::to_string);
    let domain = cred.and_then(|c| c.child_text("domain")).map(ToString::to_string);
    let profile_name = cred.and_then(|c| c.child_text("profileName")).map(ToString::to_string);
    let password_base64 = cred.and_then(|c| c.child_text("password")).map(ToString::to_string);

    let display_name = if display.is_empty() { host.clone() } else { display };
    if let (Some(pn), None) = (&profile_name, &user_name) {
        warnings.push(format!("服务器“{display_name}”引用的凭据档案“{pn}”暂未解析。"));
    }

    let port = node
        .child("connectionSettings")
        .and_then(|c| c.child_text("port"))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
        .unwrap_or(3389);

    RdgServerNode {
        host,
        display_name,
        port,
        comment,
        user_name,
        domain,
        profile_name,
        password_base64,
    }
}

pub fn import_rdg(
    factory: &SqliteConnectionFactory,
    vault: &CredentialVault,
    rdg_path: &Path,
    target_parent_group_id: Option<Uuid>,
) -> Result<RdgImportReport, RdgError> {
    let file = parse_rdg_file(rdg_path)?;
    let mut warnings = file.warnings.clone();
    if file.schema_version < 3 {
        warnings.push(format!(
            "结构版本 {} 较旧（programVersion={}），已按兼容模式解析。",
            file.schema_version, file.program_version
        ));
    }

    let groups_repo = ServerGroupRepository::new(factory.clone());
    let servers_repo = ServerRepository::new(factory.clone());
    let creds_repo = CredentialProfileRepository::new(factory.clone());
    let audit = SqliteAuditLog::new(factory.clone());

    let mut profile_cache: HashMap<String, Uuid> = HashMap::new();
    let mut groups_created = 0usize;
    let mut servers_created = 0usize;
    let mut passwords_imported = 0usize;
    let mut undecryptable = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn walk_group(
        node: &RdgGroupNode,
        parent_id: Option<Uuid>,
        groups_repo: &ServerGroupRepository,
        servers_repo: &ServerRepository,
        creds_repo: &CredentialProfileRepository,
        vault: &CredentialVault,
        profile_cache: &mut HashMap<String, Uuid>,
        groups_created: &mut usize,
        servers_created: &mut usize,
        passwords_imported: &mut usize,
        undecryptable: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) -> Result<(), RdgError> {
        let now = chrono::Utc::now();
        let gid = Uuid::new_v4();
        groups_repo.add(&ServerGroup {
            id: gid,
            parent_id,
            name: node.name.clone(),
            sort_order: 0,
            settings_json: None,
            created_at: now,
            updated_at: now,
        })?;
        *groups_created += 1;

        for srv in &node.servers {
            if srv.host.is_empty() {
                warnings.push(format!("跳过一台缺少主机名的服务器（显示名“{}”）。", srv.display_name));
                continue;
            }
            let mut cred_id = None;
            if let Some(user) = &srv.user_name {
                let cache_key = format!(
                    "{}\\{}\\{}",
                    srv.domain.as_deref().unwrap_or(""),
                    user,
                    srv.password_base64.as_deref().unwrap_or("")
                );
                let pid = if let Some(&existing) = profile_cache.get(&cache_key) {
                    if let Some(pw_b64) = &srv.password_base64
                        && try_decrypt_rdg_password(pw_b64).is_none()
                    {
                        undecryptable.push(format!("{}（{}）", srv.display_name, srv.host));
                    }
                    existing
                } else {
                    let pid = Uuid::new_v4();
                    let name = match &srv.domain {
                        Some(d) if !d.is_empty() => format!("{d}\\{user}"),
                        _ => user.clone(),
                    };
                    creds_repo.add(&CredentialProfile {
                        id: pid,
                        name,
                        username: user.clone(),
                        domain: srv.domain.clone(),
                        auth_type: SshAuthType::Password,
                        key_path: None,
                        has_password: false,
                        created_at: now,
                        updated_at: now,
                    })?;
                    profile_cache.insert(cache_key, pid);

                    if let Some(pw_b64) = &srv.password_base64 {
                        match try_decrypt_rdg_password(pw_b64) {
                            None => undecryptable.push(format!("{}（{}）", srv.display_name, srv.host)),
                            Some(plain) => {
                                if vault.status() == VaultStatus::Locked {
                                    undecryptable.push(format!(
                                        "{}（{}）— 密码已解出，但凭据库未解锁，未保存",
                                        srv.display_name, srv.host
                                    ));
                                } else if vault.set_password(&pid, &plain).is_ok() {
                                    *passwords_imported += 1;
                                } else {
                                    undecryptable.push(format!(
                                        "{}（{}）— 保存到凭据库失败",
                                        srv.display_name, srv.host
                                    ));
                                }
                            }
                        }
                    }
                    pid
                };
                cred_id = Some(pid);
            }

            servers_repo.add(&Server {
                id: Uuid::new_v4(),
                group_id: gid,
                name: srv.display_name.clone(),
                host: srv.host.clone(),
                port: srv.port,
                os_type: OsType::Windows,
                protocol: ConnectionProtocol::Rdp,
                notes: srv.comment.clone(),
                tags_json: None,
                credential_profile_id: cred_id,
                gateway_profile_id: None,
                settings_json: None,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            })?;
            *servers_created += 1;
        }

        for child in &node.groups {
            walk_group(
                child,
                Some(gid),
                groups_repo,
                servers_repo,
                creds_repo,
                vault,
                profile_cache,
                groups_created,
                servers_created,
                passwords_imported,
                undecryptable,
                warnings,
            )?;
        }
        Ok(())
    }

    if !file.root.servers.is_empty() {
        let root_only = RdgGroupNode {
            name: file.root.name.clone(),
            groups: Vec::new(),
            servers: file.root.servers.clone(),
        };
        walk_group(
            &root_only,
            target_parent_group_id,
            &groups_repo,
            &servers_repo,
            &creds_repo,
            vault,
            &mut profile_cache,
            &mut groups_created,
            &mut servers_created,
            &mut passwords_imported,
            &mut undecryptable,
            &mut warnings,
        )?;
    }
    for top in &file.root.groups {
        walk_group(
            top,
            target_parent_group_id,
            &groups_repo,
            &servers_repo,
            &creds_repo,
            vault,
            &mut profile_cache,
            &mut groups_created,
            &mut servers_created,
            &mut passwords_imported,
            &mut undecryptable,
            &mut warnings,
        )?;
    }

    let summary = format!(
        "groups={groups_created};servers={servers_created};pw={passwords_imported};undecryptable={}",
        undecryptable.len()
    );
    audit.record("import.rdg", None, "ok", Some(&summary));

    Ok(RdgImportReport {
        groups_created,
        servers_created,
        passwords_imported,
        passwords_undecryptable: undecryptable.len(),
        undecryptable_servers: undecryptable,
        warnings,
    })
}
