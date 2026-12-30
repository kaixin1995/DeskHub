use std::collections::HashMap;

use chrono::Utc;
use deskhub_domain::{ConnectionProtocol, OsType, Server, ServerGroup, ServerSettings};
use deskhub_storage::{
    ServerGroupRepository, ServerRepository, SqliteConnectionFactory, StorageError,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum PortError {
    #[error("CSV 错误：{0}")]
    Csv(#[from] csv::Error),
    #[error("JSON 错误：{0}")]
    Json(#[from] serde_json::Error),
    #[error("存储错误：{0}")]
    Storage(#[from] StorageError),
    #[error("格式错误：{0}")]
    Format(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DuplicatePolicy {
    Skip,
    Overwrite,
    Merge,
}

/// 导出/导入交换行（红线 #6：严禁包含密码字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerExportRow {
    pub group: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub os_type: OsType,
    #[serde(default)]
    pub protocol: ConnectionProtocol,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub color_tag: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub total_rows: usize,
    pub valid_rows: usize,
    pub duplicate_rows: usize,
    pub invalid_rows: usize,
    pub sample_lines: Vec<String>,
}

pub fn export_servers_json(factory: &SqliteConnectionFactory) -> Result<String, PortError> {
    let rows = collect_export_rows(factory)?;
    Ok(serde_json::to_string_pretty(&rows)?)
}

pub fn export_servers_csv(factory: &SqliteConnectionFactory) -> Result<String, PortError> {
    let rows = collect_export_rows(factory)?;
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record(["group", "name", "host", "port", "osType", "protocol", "notes", "tags", "colorTag"])?;
    for r in rows {
        wtr.write_record([
            r.group,
            r.name,
            r.host,
            r.port.to_string(),
            if r.os_type == OsType::Linux { "Linux".into() } else { "Windows".into() },
            format!("{:?}", r.protocol),
            r.notes.unwrap_or_default(),
            r.tags.join(";"),
            r.color_tag.unwrap_or_default(),
        ])?;
    }
    let bytes = wtr.into_inner().map_err(|e| csv::Error::from(e.into_error()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn import_servers_json(
    factory: &SqliteConnectionFactory,
    raw_json: &str,
    policy: DuplicatePolicy,
) -> Result<ImportSummary, PortError> {
    let cleaned = raw_json.trim_start_matches('\u{feff}');
    let rows: Vec<ServerExportRow> = serde_json::from_str(cleaned)?;
    apply_import_rows(factory, rows, policy)
}

pub fn parse_servers_csv(raw_csv: &str) -> Result<Vec<ServerExportRow>, PortError> {
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(raw_csv.as_bytes());
    let headers: Vec<String> = rdr
        .headers()?
        .iter()
        .map(|h| h.trim().trim_start_matches('\u{feff}').to_ascii_lowercase())
        .collect();
    let idx = |names: &[&str]| -> Option<usize> {
        headers.iter().position(|h| names.iter().any(|n| h == n))
    };
    let i_group = idx(&["group", "groupname", "分组"]);
    let i_name = idx(&["name", "displayname", "名称"]);
    let i_host = idx(&["host", "hostname", "ip", "address", "主机"]);
    if i_host.is_none() {
        return Err(PortError::Format(
            "CSV 缺少主机列（支持表头：host / hostname / ip / address / 主机）。".into(),
        ));
    }
    let i_port = idx(&["port", "端口"]);
    let i_os = idx(&["ostype", "os", "系统"]);
    let i_proto = idx(&["protocol", "协议"]);
    let i_notes = idx(&["notes", "note", "备注"]);
    let i_tags = idx(&["tags", "标签"]);
    let i_color = idx(&["colortag", "color", "色标"]);

    let mut rows = Vec::new();
    for rec in rdr.records() {
        let rec = rec?;
        let get = |pos: Option<usize>| -> String {
            pos.and_then(|p| rec.get(p))
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let host = get(i_host);
        if host.is_empty() {
            continue;
        }
        let os_raw = get(i_os).to_ascii_lowercase();
        let os_type = if os_raw == "linux" || os_raw == "1" {
            OsType::Linux
        } else {
            OsType::Windows
        };
        let proto_raw = get(i_proto).to_ascii_lowercase();
        let protocol = match proto_raw.as_str() {
            "rdp" | "1" => ConnectionProtocol::Rdp,
            "ssh" | "2" => ConnectionProtocol::Ssh,
            "krp" | "kuku" | "3" => ConnectionProtocol::Krp,
            _ => ConnectionProtocol::Auto,
        };
        let default_port = match protocol {
            ConnectionProtocol::Ssh => deskhub_domain::DEFAULT_SSH_PORT,
            ConnectionProtocol::Krp => deskhub_domain::DEFAULT_KRP_PORT,
            ConnectionProtocol::Rdp => deskhub_domain::DEFAULT_RDP_PORT,
            ConnectionProtocol::Auto => os_type.default_port(),
        };
        let port = get(i_port).parse::<u16>().ok().filter(|&p| p > 0).unwrap_or(default_port);
        let name = {
            let n = get(i_name);
            if n.is_empty() { host.clone() } else { n }
        };
        let group = {
            let g = get(i_group);
            if g.is_empty() { "未分组".into() } else { g }
        };
        let notes = {
            let n = get(i_notes);
            if n.is_empty() { None } else { Some(n) }
        };
        let tags: Vec<String> = get(i_tags)
            .split([';', ','])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let color_tag = {
            let c = get(i_color);
            if c.is_empty() { None } else { Some(c) }
        };
        rows.push(ServerExportRow {
            group,
            name,
            host,
            port,
            os_type,
            protocol,
            notes,
            tags,
            color_tag,
        });
    }
    Ok(rows)
}

pub fn import_servers_csv(
    factory: &SqliteConnectionFactory,
    raw_csv: &str,
    policy: DuplicatePolicy,
) -> Result<ImportSummary, PortError> {
    let rows = parse_servers_csv(raw_csv)?;
    apply_import_rows(factory, rows, policy)
}

pub fn preview_servers_import(
    factory: &SqliteConnectionFactory,
    raw: &str,
    is_csv: bool,
) -> Result<ImportPreview, PortError> {
    let cleaned = raw.trim_start_matches('\u{feff}');
    let rows = if is_csv {
        parse_servers_csv(cleaned)?
    } else {
        serde_json::from_str::<Vec<ServerExportRow>>(cleaned)?
    };
    let servers_repo = ServerRepository::new(factory.clone());
    let mut existing_keys: std::collections::HashSet<(String, u16)> = servers_repo
        .get_all()?
        .into_iter()
        .map(|s| (s.host.trim().to_ascii_lowercase(), s.port))
        .collect();

    let total_rows = rows.len();
    let mut valid_rows = 0usize;
    let mut duplicate_rows = 0usize;
    let mut invalid_rows = 0usize;
    let mut sample_lines = Vec::new();
    for r in &rows {
        let host = r.host.trim();
        if host.is_empty() {
            invalid_rows += 1;
            continue;
        }
        let default_port = match r.protocol {
            ConnectionProtocol::Rdp => 3389,
            ConnectionProtocol::Ssh => 22,
            ConnectionProtocol::Krp => deskhub_domain::DEFAULT_KRP_PORT,
            ConnectionProtocol::Auto => r.os_type.default_port(),
        };
        let eff_port = if r.port > 0 { r.port } else { default_port };
        let eff_name = if r.name.trim().is_empty() { host } else { r.name.trim() };
        valid_rows += 1;
        let key = (host.to_ascii_lowercase(), eff_port);
        let is_dup = !existing_keys.insert(key);
        if is_dup {
            duplicate_rows += 1;
        }
        if sample_lines.len() < 40 {
            sample_lines.push(format!(
                "{} [{}] {}:{} ({:?}){}",
                eff_name,
                if r.group.trim().is_empty() { "未分组" } else { r.group.trim() },
                host,
                eff_port,
                r.protocol,
                if is_dup { " · 重复" } else { "" }
            ));
        }
    }
    Ok(ImportPreview {
        total_rows,
        valid_rows,
        duplicate_rows,
        invalid_rows,
        sample_lines,
    })
}

fn collect_export_rows(factory: &SqliteConnectionFactory) -> Result<Vec<ServerExportRow>, PortError> {
    let groups = ServerGroupRepository::new(factory.clone()).get_all()?;
    let servers = ServerRepository::new(factory.clone()).get_all()?;
    let group_names: HashMap<Uuid, String> = groups.into_iter().map(|g| (g.id, g.name)).collect();

    Ok(servers
        .into_iter()
        .map(|s| {
            let parsed_settings = ServerSettings::parse(s.settings_json.as_deref());
            let tags = s.parsed_tags();
            ServerExportRow {
                group: group_names
                    .get(&s.group_id)
                    .cloned()
                    .unwrap_or_else(|| "未分组".into()),
                name: s.name,
                host: s.host,
                port: s.port,
                os_type: s.os_type,
                protocol: s.protocol,
                notes: s.notes,
                tags,
                color_tag: parsed_settings.color_tag,
            }
        })
        .collect())
}

fn apply_import_rows(
    factory: &SqliteConnectionFactory,
    rows: Vec<ServerExportRow>,
    policy: DuplicatePolicy,
) -> Result<ImportSummary, PortError> {
    let groups_repo = ServerGroupRepository::new(factory.clone());
    let servers_repo = ServerRepository::new(factory.clone());

    let mut group_by_name: HashMap<String, Uuid> = groups_repo
        .get_all()?
        .into_iter()
        .map(|g| (g.name, g.id))
        .collect();
    let existing = servers_repo.get_all()?;
    let mut existing_by_target: HashMap<(String, u16), Server> = existing
        .into_iter()
        .map(|s| ((s.host.to_ascii_lowercase(), s.port), s))
        .collect();

    let mut summary = ImportSummary {
        created: 0,
        updated: 0,
        skipped: 0,
    };
    let now = Utc::now();

    for row in rows {
        let clean_host = row.host.trim().to_string();
        if clean_host.is_empty() {
            summary.skipped += 1;
            continue;
        }
        let default_port = match row.protocol {
            ConnectionProtocol::Rdp => 3389,
            ConnectionProtocol::Ssh => 22,
            ConnectionProtocol::Krp => deskhub_domain::DEFAULT_KRP_PORT,
            ConnectionProtocol::Auto => row.os_type.default_port(),
        };
        let port = if row.port > 0 { row.port } else { default_port };
        let clean_name = if row.name.trim().is_empty() {
            clean_host.clone()
        } else {
            row.name.trim().to_string()
        };
        let gname = if row.group.trim().is_empty() {
            "未分组".to_string()
        } else {
            row.group.trim().to_string()
        };
        let gid = if let Some(&id) = group_by_name.get(&gname) {
            id
        } else if gname == "未分组" {
            let id = groups_repo.ensure_ungrouped()?;
            group_by_name.insert(gname, id);
            id
        } else {
            let id = Uuid::new_v4();
            groups_repo.add(&ServerGroup {
                id,
                parent_id: None,
                name: gname.clone(),
                sort_order: 0,
                settings_json: None,
                created_at: now,
                updated_at: now,
            })?;
            group_by_name.insert(gname, id);
            id
        };

        let key = (clean_host.to_ascii_lowercase(), port);
        let tags_json = if row.tags.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&row.tags)?)
        };

        if let Some(old) = existing_by_target.get_mut(&key) {
            match policy {
                DuplicatePolicy::Skip => {
                    summary.skipped += 1;
                }
                DuplicatePolicy::Overwrite => {
                    old.group_id = gid;
                    old.name = clean_name;
                    old.os_type = row.os_type;
                    old.protocol = row.protocol;
                    old.notes = row.notes;
                    old.tags_json = tags_json;
                    if let Some(ref c) = row.color_tag {
                        // 合并 colorTag 至现有 settings_json，避免覆盖丢失已有 RDP/SSH/KRP 高级配置
                        let mut parsed = ServerSettings::parse(old.settings_json.as_deref());
                        parsed.color_tag = Some(c.clone());
                        old.settings_json = Some(parsed.serialize());
                    }
                    servers_repo.update(old)?;
                    summary.updated += 1;
                }
                DuplicatePolicy::Merge => {
                    let mut changed = false;
                    if old.notes.is_none() && row.notes.is_some() {
                        old.notes = row.notes;
                        changed = true;
                    }
                    if old.tags_json.is_none() && tags_json.is_some() {
                        old.tags_json = tags_json;
                        changed = true;
                    }
                    if let Some(ref c) = row.color_tag {
                        let mut parsed = ServerSettings::parse(old.settings_json.as_deref());
                        if parsed.color_tag.is_none() {
                            parsed.color_tag = Some(c.clone());
                            old.settings_json = Some(parsed.serialize());
                            changed = true;
                        }
                    }
                    if changed {
                        servers_repo.update(old)?;
                        summary.updated += 1;
                    } else {
                        summary.skipped += 1;
                    }
                }
            }
        } else {
            let settings_json = row.color_tag.as_ref().map(|c| {
                ServerSettings {
                    color_tag: Some(c.clone()),
                    ..Default::default()
                }
                .serialize()
            });
            let new_srv = Server {
                id: Uuid::new_v4(),
                group_id: gid,
                name: clean_name,
                host: clean_host,
                port,
                os_type: row.os_type,
                protocol: row.protocol,
                notes: row.notes,
                tags_json,
                credential_profile_id: None,
                gateway_profile_id: None,
                settings_json,
                sort_order: 0,
                created_at: now,
                updated_at: now,
            };
            servers_repo.add(&new_srv)?;
            existing_by_target.insert(key, new_srv);
            summary.created += 1;
        }
    }

    Ok(summary)
}
