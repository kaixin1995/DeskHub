use base64::Engine;

/// 远程快捷维护动作（严格遵守红线 #14）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdpMaintenanceAction {
    RepairClipboard,
    TaskManager,
    SecurityScreen,
    RestartExplorer,
}

/// Win+R 运行框 Edit 控件存在约 259 字符长度上限；沿用原项目短别名 + UTF-16LE Base64 控制在 ~212 字符内。
pub const MAX_RUN_COMMAND_LENGTH: usize = 259;

pub fn build_compact_launch_command(action: RdpMaintenanceAction) -> Option<String> {
    let target = match action {
        RdpMaintenanceAction::RepairClipboard => "rdpclip",
        RdpMaintenanceAction::RestartExplorer => "explorer",
        _ => return None,
    };
    let script = format!("$s=(ps -id $pid).si;ps {target} -ea 0|? si -eq $s|spps -f;saps {target}");
    let utf16_bytes: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16_bytes);
    Some(format!("powershell -w hidden -e {encoded}"))
}

/// 返回标准 RDP 键盘扫描码序列 `(scancode, extended, is_release)`。
pub fn chord_events(keys: &[(u16, bool)]) -> Vec<(u16, bool, bool)> {
    let mut out = Vec::with_capacity(keys.len() * 2);
    for &(code, ext) in keys {
        out.push((code, ext, false));
    }
    for &(code, ext) in keys.iter().rev() {
        out.push((code, ext, true));
    }
    out
}

/// 红线 #14：安全界面固定发 Ctrl+Alt+End (0x1d, 0x38, 0x4f ext)，而非 Ctrl+Alt+Del。
pub fn security_screen_events() -> Vec<(u16, bool, bool)> {
    chord_events(&[(0x1d, false), (0x38, false), (0x4f, true)])
}

/// 任务管理器 Ctrl+Shift+Esc (0x1d, 0x2a, 0x01)。
pub fn task_manager_events() -> Vec<(u16, bool, bool)> {
    chord_events(&[(0x1d, false), (0x2a, false), (0x01, false)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_command_fits_within_win_r_limit() {
        let clip = build_compact_launch_command(RdpMaintenanceAction::RepairClipboard).unwrap();
        let exp = build_compact_launch_command(RdpMaintenanceAction::RestartExplorer).unwrap();
        assert!(clip.len() <= MAX_RUN_COMMAND_LENGTH, "len={}", clip.len());
        assert!(exp.len() <= MAX_RUN_COMMAND_LENGTH, "len={}", exp.len());
    }
}
