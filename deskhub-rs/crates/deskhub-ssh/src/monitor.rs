//! 无 Agent Linux 资源监控采集脚本与解析器（严格遵守红线 #19：显式重置 PATH 防劫持 + BusyBox 降级）。

use serde::{Deserialize, Serialize};

/// 纯 POSIX shell 每 2 秒输出一帧原始 `/proc` 与 `df` 数据，被控端零依赖零安装。
/// 红线 #19：首行显式重置安全 PATH 防止远端恶意/异常 PATH 劫持。
pub const POSIX_MONITOR_SCRIPT: &str = r#"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH
while true; do
  echo "__DH_FRAME_BEGIN__"
  head -n 1 /proc/stat 2>/dev/null || true
  echo "__DH_MEM__"
  grep -E '^(MemTotal|MemAvailable|MemFree|Buffers|Cached|SwapTotal|SwapFree):' /proc/meminfo 2>/dev/null || true
  echo "__DH_LOAD__"
  cat /proc/loadavg 2>/dev/null || true
  echo "__DH_NET__"
  cat /proc/net/dev 2>/dev/null || true
  echo "__DH_DISK__"
  df -Pk / 2>/dev/null | tail -n 1 || true
  echo "__DH_FRAME_END__"
  sleep 2
done"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSystemInfo {
    pub hostname: String,
    pub os_name: String,
    pub kernel: String,
    pub arch: String,
    pub cpu_cores: u32,
    pub uptime_text: String,
}

/// 一次性静态系统信息探针（显式重置 PATH，兼容 Alpine/BusyBox）。
pub const POSIX_HOST_INFO_SCRIPT: &str = r#"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin; export PATH
echo "__HOST__$(hostname 2>/dev/null || cat /etc/hostname 2>/dev/null || echo unknown)"
echo "__OS__$(grep -E '^PRETTY_NAME=' /etc/os-release 2>/dev/null | head -n 1 | cut -d= -f2- | tr -d '\"' || uname -o 2>/dev/null || echo Linux)"
echo "__KERNEL__$(uname -r 2>/dev/null || echo unknown)"
echo "__ARCH__$(uname -m 2>/dev/null || echo unknown)"
echo "__CORES__$(nproc 2>/dev/null || grep -c '^processor' /proc/cpuinfo 2>/dev/null || echo 1)"
echo "__UPTIME__$(uptime -p 2>/dev/null || awk '{d=int($1/86400);h=int(($1%86400)/3600);m=int(($1%3600)/60);printf "%dd %dh %dm",d,h,m}' /proc/uptime 2>/dev/null || echo '-')"
"#;

pub fn parse_host_system_info(raw: &str) -> HostSystemInfo {
    let mut info = HostSystemInfo::default();
    for line in raw.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("__HOST__") {
            info.hostname = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("__OS__") {
            info.os_name = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("__KERNEL__") {
            info.kernel = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("__ARCH__") {
            info.arch = v.trim().to_string();
        } else if let Some(v) = t.strip_prefix("__CORES__") {
            info.cpu_cores = v.trim().parse().unwrap_or(1);
        } else if let Some(v) = t.strip_prefix("__UPTIME__") {
            info.uptime_text = v.trim().to_string();
        }
    }
    info
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuRawCounters {
    pub total: u64,
    pub idle: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshResourceFrame {
    pub cpu_percent: f64,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub mem_percent: f64,
    pub disk_used_gb: f64,
    pub disk_total_gb: f64,
    pub disk_percent: f64,
    pub net_rx_bytes_per_sec: f64,
    pub net_tx_bytes_per_sec: f64,
    pub load_1m: f64,
}

#[derive(Debug, Default)]
pub struct ResourceFrameParser {
    prev_cpu: Option<CpuRawCounters>,
    prev_net: Option<(u64, u64)>,
}

impl ResourceFrameParser {
    pub fn parse_frame(&mut self, block: &str, interval_secs: f64) -> Option<SshResourceFrame> {
        let mut section = "cpu";
        let mut cpu_now: Option<CpuRawCounters> = None;
        let mut mem_total_kb = 0u64;
        let mut mem_avail_kb = None::<u64>;
        let mut mem_free_kb = 0u64;
        let mut buffers_kb = 0u64;
        let mut cached_kb = 0u64;
        let mut load_1m = 0.0f64;
        let mut net_rx = 0u64;
        let mut net_tx = 0u64;
        let mut disk_total_kb = 0u64;
        let mut disk_used_kb = 0u64;

        for raw_line in block.lines() {
            let line = raw_line.trim();
            match line {
                "__DH_FRAME_BEGIN__" | "__DH_FRAME_END__" | "" => continue,
                "__DH_MEM__" => { section = "mem"; continue; }
                "__DH_LOAD__" => { section = "load"; continue; }
                "__DH_NET__" => { section = "net"; continue; }
                "__DH_DISK__" => { section = "disk"; continue; }
                _ => {}
            }

            match section {
                "cpu" if line.starts_with("cpu ") => {
                    let nums: Vec<u64> = line
                        .split_whitespace()
                        .skip(1)
                        .filter_map(|s| s.parse::<u64>().ok())
                        .collect();
                    if nums.len() >= 4 {
                        let total: u64 = nums.iter().sum();
                        let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
                        cpu_now = Some(CpuRawCounters { total, idle });
                    }
                }
                "mem" => {
                    let mut parts = line.split_whitespace();
                    if let (Some(k), Some(v)) = (parts.next(), parts.next().and_then(|s| s.parse::<u64>().ok())) {
                        match k {
                            "MemTotal:" => mem_total_kb = v,
                            "MemAvailable:" => mem_avail_kb = Some(v),
                            "MemFree:" => mem_free_kb = v,
                            "Buffers:" => buffers_kb = v,
                            "Cached:" => cached_kb = v,
                            _ => {}
                        }
                    }
                }
                "load" => {
                    if let Some(first) = line.split_whitespace().next() {
                        load_1m = first.parse::<f64>().unwrap_or(0.0);
                    }
                }
                "net" => {
                    if let Some((iface, rest)) = line.split_once(':') {
                        let iface = iface.trim();
                        if iface != "lo" && !iface.is_empty() {
                            let nums: Vec<u64> = rest
                                .split_whitespace()
                                .filter_map(|s| s.parse::<u64>().ok())
                                .collect();
                            if nums.len() >= 9 {
                                net_rx = net_rx.saturating_add(nums[0]);
                                net_tx = net_tx.saturating_add(nums[8]);
                            }
                        }
                    }
                }
                "disk" => {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 5
                        && let (Ok(total), Ok(used)) = (parts[1].parse::<u64>(), parts[2].parse::<u64>()) {
                            disk_total_kb = total;
                            disk_used_kb = used;
                        }
                }
                _ => {}
            }
        }

        let cpu_percent = match (&self.prev_cpu, &cpu_now) {
            (Some(prev), Some(now)) if now.total > prev.total => {
                let dt = (now.total - prev.total) as f64;
                let di = now.idle.saturating_sub(prev.idle) as f64;
                ((dt - di) / dt * 100.0).clamp(0.0, 100.0)
            }
            _ => 0.0,
        };
        if cpu_now.is_some() {
            self.prev_cpu = cpu_now;
        }

        let dt = interval_secs.max(0.5);
        let (rx_rate, tx_rate) = match self.prev_net {
            Some((prx, ptx)) => (
                net_rx.saturating_sub(prx) as f64 / dt,
                net_tx.saturating_sub(ptx) as f64 / dt,
            ),
            None => (0.0, 0.0),
        };
        self.prev_net = Some((net_rx, net_tx));

        let avail = mem_avail_kb.unwrap_or_else(|| mem_free_kb + buffers_kb + cached_kb);
        let mem_used_kb = mem_total_kb.saturating_sub(avail);
        let mem_percent = if mem_total_kb > 0 {
            (mem_used_kb as f64 / mem_total_kb as f64 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let disk_percent = if disk_total_kb > 0 {
            (disk_used_kb as f64 / disk_total_kb as f64 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };

        Some(SshResourceFrame {
            cpu_percent,
            mem_used_mb: mem_used_kb / 1024,
            mem_total_mb: mem_total_kb / 1024,
            mem_percent,
            disk_used_gb: disk_used_kb as f64 / (1024.0 * 1024.0),
            disk_total_gb: disk_total_kb as f64 / (1024.0 * 1024.0),
            disk_percent,
            net_rx_bytes_per_sec: rx_rate,
            net_tx_bytes_per_sec: tx_rate,
            load_1m,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_two_frames_and_computes_deltas() {
        let mut p = ResourceFrameParser::default();
        let f1 = "__DH_FRAME_BEGIN__\ncpu  100 0 50 850 0 0 0 0\n__DH_MEM__\nMemTotal: 8192000 kB\nMemAvailable: 4096000 kB\n__DH_LOAD__\n0.42 0.30 0.25 1/120 99\n__DH_NET__\neth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n__DH_DISK__\n/dev/vda1 104857600 52428800 52428800 50% /\n__DH_FRAME_END__\n";
        let f2 = "__DH_FRAME_BEGIN__\ncpu  150 0 100 950 0 0 0 0\n__DH_MEM__\nMemTotal: 8192000 kB\nMemAvailable: 2048000 kB\n__DH_LOAD__\n1.25 0.50 0.30 2/120 101\n__DH_NET__\neth0: 5000 0 0 0 0 0 0 0 10000 0 0 0 0 0 0 0\n__DH_DISK__\n/dev/vda1 104857600 52428800 52428800 50% /\n__DH_FRAME_END__\n";

        let r1 = p.parse_frame(f1, 2.0).unwrap();
        assert!((r1.mem_percent - 50.0).abs() < 0.1);
        let r2 = p.parse_frame(f2, 2.0).unwrap();
        assert!((r2.cpu_percent - 50.0).abs() < 0.1);
        assert!((r2.mem_percent - 75.0).abs() < 0.1);
        assert!((r2.net_rx_bytes_per_sec - 2000.0).abs() < 0.1);
        assert!((r2.net_tx_bytes_per_sec - 4000.0).abs() < 0.1);
    }
}
