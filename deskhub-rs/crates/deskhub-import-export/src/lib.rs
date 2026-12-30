//! RDG / CSV / JSON / .rdp / 偏好白名单 / .deskhubbk 迁移包导入导出模块。

pub mod csv_json;
pub mod migration_package;
pub mod preferences;
pub mod rdg;
pub mod rdp_export;

pub use csv_json::*;
pub use migration_package::*;
pub use preferences::*;
pub use rdg::*;
pub use rdp_export::*;

/// 偏好导入导出 18 项白名单键（与原 `PreferencesService.cs` 100% 一致）。
pub const PREFERENCE_WHITELIST_KEYS: &[&str] = &[
    "ui.themePreference",
    "ui.showStatusBar",
    "ui.layoutMode",
    "ui.fullscreenTopBarMode",
    "ui.barPosition",
    "ui.barTriggerMode",
    "ui.barPinned",
    "ui.fullscreenQuickSwitch",
    "ui.fullscreenMonitor",
    "ui.batchConnectConcurrency",
    "ui.autoReconnect.enabled",
    "ui.autoReconnect.max",
    "ui.autoReconnect.delays",
    "ui.closeAction",
    "ui.minimizeToTray",
    "ui.soundOnDisconnect",
    "ui.restoreTabsOnStart",
    "ui.aiSafetyMode",
    "ai.contextWindow",
    "credentials.defaultProfileId",
];
