use serde::{Deserialize, Serialize};

/// 断线自动重连策略（默认 5s / 15s / 60s × 3 次）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReconnectPolicy {
    pub enabled: bool,
    pub max_attempts: u32,
    pub delays_ms: Vec<u64>,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: 3,
            delays_ms: vec![5_000, 15_000, 60_000],
        }
    }
}

impl ReconnectPolicy {
    pub fn delay_for_attempt(&self, attempt_index: u32) -> u64 {
        if self.delays_ms.is_empty() {
            return 5_000;
        }
        let idx = (attempt_index as usize).min(self.delays_ms.len() - 1);
        self.delays_ms[idx]
    }
}

/// 红线 #10：扩展断开原因码 5（被另一处连接取代）永不自动重连，防止两端无限互踢；
/// 同时对正常注销/用户主动断开/永久认证策略拒绝（1, 2, 7..=12）也不自动重连。
pub const EXTENDED_REASON_REPLACED_BY_OTHER_CONNECTION: u32 = 5;

#[inline]
pub fn suppress_auto_reconnect(extended_disconnect_reason: u32) -> bool {
    matches!(
        extended_disconnect_reason,
        1 | 2 | EXTENDED_REASON_REPLACED_BY_OTHER_CONNECTION | 7..=12
    )
}

/// 重连连点防重入冷却时间（毫秒，红线 #11）。
pub const RECONNECT_COOLDOWN_MS: u64 = 600;
