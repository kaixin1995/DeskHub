use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;
use deskhub_storage::{SettingsRepository, StorageError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const PREFERENCES_FORMAT_VERSION: i32 = 1;

#[derive(Debug, Error)]
pub enum PreferencesError {
    #[error("I/O 错误：{0}")]
    Io(#[from] std::io::Error),
    #[error("JSON 解析错误：{0}")]
    Json(#[from] serde_json::Error),
    #[error("存储错误：{0}")]
    Storage(#[from] StorageError),
    #[error("{0}")]
    UnsupportedVersion(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PreferencesFile {
    format_version: i32,
    exported_at: String,
    settings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferencesImportResult {
    pub applied: usize,
    pub ignored_keys: Vec<String>,
    pub rejected_entries: Vec<String>,
    pub note: String,
}

/// 校验单个白名单偏好项；返回 `None` 表示合法，否则为拒绝原因（与原 `PreferencesService.cs` 完全一致）。
#[allow(clippy::result_unit_err)]
pub fn validate_preference(key: &str, value: &str) -> Result<Option<&'static str>, ()> {
    let err = match key {
        "ui.themePreference" => {
            if matches!(value, "system" | "light" | "dark") { None } else { Some("主题值只能是 system/light/dark") }
        }
        "ui.showStatusBar" => {
            if matches!(value, "auto" | "always" | "never") { None } else { Some("状态栏显示模式只能是 auto/always/never") }
        }
        "ui.layoutMode" => {
            if matches!(value, "classic" | "modern") { None } else { Some("布局值只能是 classic/modern") }
        }
        "ui.fullscreenTopBarMode" => {
            if matches!(value, "always" | "auto" | "hidden") { None } else { Some("顶部栏模式只能是 always/auto/hidden") }
        }
        "ui.barPosition" => {
            if matches!(value, "top" | "left" | "right") { None } else { Some("悬浮栏位置只能是 top/left/right") }
        }
        "ui.barTriggerMode" => {
            if matches!(value, "handle" | "hotspot") { None } else { Some("悬浮栏呼出方式只能是 handle/hotspot") }
        }
        "ui.barPinned"
        | "ui.fullscreenQuickSwitch"
        | "ui.autoReconnect.enabled"
        | "ui.minimizeToTray"
        | "ui.soundOnDisconnect"
        | "ui.restoreTabsOnStart" => {
            if matches!(value, "0" | "1") { None } else { Some("只能是 0 或 1") }
        }
        "ui.fullscreenMonitor" => {
            if value == "auto" || value.parse::<i32>().is_ok_and(|m| m >= 0) { None } else { Some("显示器必须是 auto 或非负整数索引") }
        }
        "ui.batchConnectConcurrency" => {
            if value.parse::<i32>().is_ok_and(|n| (1..=20).contains(&n)) { None } else { Some("批量并发必须是 1–20") }
        }
        "ui.autoReconnect.max" => {
            if value.parse::<i32>().is_ok_and(|n| (1..=10).contains(&n)) { None } else { Some("重连上限必须是 1–10") }
        }
        "ui.autoReconnect.delays" => {
            let ok = !value.is_empty()
                && value.split(',').all(|p| p.trim().parse::<i32>().is_ok_and(|ms| ms >= 500));
            if ok { None } else { Some("重连间隔必须是 ≥500 的毫秒列表（逗号分隔）") }
        }
        "ui.closeAction" => {
            if matches!(value, "ask" | "tray" | "exit") { None } else { Some("关闭行为只能是 ask/tray/exit") }
        }
        "ui.aiSafetyMode" => {
            if matches!(value, "copilot" | "readonly" | "autonomous") { None } else { Some("AI 安全模式只能是 copilot/readonly/autonomous") }
        }
        "ai.contextWindow" => {
            if value.parse::<i32>().is_ok_and(|n| (4096..=1_048_576).contains(&n)) { None } else { Some("模型上下文长度必须是 4096–1048576") }
        }
        "credentials.defaultProfileId" => {
            if value.is_empty() || Uuid::parse_str(value).is_ok() { None } else { Some("必须是 GUID 或空") }
        }
        _ => return Err(()),
    };
    Ok(err)
}

pub fn export_preferences(settings: &SettingsRepository, path: &Path) -> Result<usize, PreferencesError> {
    let mut map = BTreeMap::new();
    for &key in crate::PREFERENCE_WHITELIST_KEYS {
        if let Some(val) = settings.get_app_setting(key)? {
            map.insert(key.to_string(), val);
        }
    }
    let count = map.len();
    let payload = PreferencesFile {
        format_version: PREFERENCES_FORMAT_VERSION,
        exported_at: Utc::now().to_rfc3339(),
        settings: map,
    };
    std::fs::write(path, serde_json::to_string_pretty(&payload)?)?;
    Ok(count)
}

/// 原子导入：只要存在任意非法值，一条也不写入。
pub fn import_preferences(
    settings: &SettingsRepository,
    path: &Path,
) -> Result<PreferencesImportResult, PreferencesError> {
    let raw = std::fs::read_to_string(path)?;
    let cleaned = raw.trim_start_matches('\u{feff}');
    let file: PreferencesFile = serde_json::from_str(cleaned)?;
    if file.format_version > PREFERENCES_FORMAT_VERSION {
        return Err(PreferencesError::UnsupportedVersion(format!(
            "偏好文件版本 {} 高于本程序支持的 {}，请升级 DeskHub。",
            file.format_version, PREFERENCES_FORMAT_VERSION
        )));
    }

    let mut ignored = Vec::new();
    let mut rejected = Vec::new();
    let mut to_apply = Vec::new();

    for (key, value) in file.settings {
        match validate_preference(&key, &value) {
            Err(()) => ignored.push(key),
            Ok(Some(reason)) => rejected.push(format!("{key}：{reason}")),
            Ok(None) => to_apply.push((key, value)),
        }
    }

    if !rejected.is_empty() {
        return Ok(PreferencesImportResult {
            applied: 0,
            ignored_keys: ignored,
            rejected_entries: rejected,
            note: "存在非法值，未应用任何偏好（原子应用）。请修正后重试。".into(),
        });
    }

    let applied = to_apply.len();
    for (k, v) in to_apply {
        settings.set_app_setting(&k, &v)?;
    }

    Ok(PreferencesImportResult {
        applied,
        ignored_keys: ignored,
        rejected_entries: rejected,
        note: if applied > 0 {
            "偏好已应用，部分设置将在重启或重新进入对应界面后完全生效。".into()
        } else {
            "文件中没有可应用的偏好。".into()
        },
    })
}
