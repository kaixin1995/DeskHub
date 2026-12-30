use serde::Serialize;
use thiserror::Error;
use windows::Win32::Foundation::{HWND, HLOCAL, LocalFree, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::Security::Cryptography::{
    CRYPTPROTECT_LOCAL_MACHINE, CRYPT_INTEGER_BLOB, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsZoomed, MB_ICONEXCLAMATION, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowPos,
};

#[derive(Debug, Error)]
pub enum Win32Error {
    #[error("DPAPI 加密失败：{0}")]
    DpapiProtect(String),
    #[error("DPAPI 解密失败：{0}")]
    DpapiUnprotect(String),
}

/// 使用 Windows DPAPI (CurrentUser) 加密数据，字节级兼容 .NET `ProtectedData.Protect`。
pub fn dpapi_protect_current_user(plain: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>, Win32Error> {
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut entropy_blob = entropy.map(|e| CRYPT_INTEGER_BLOB {
        cbData: e.len() as u32,
        pbData: e.as_ptr() as *mut u8,
    });
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            None,
            entropy_blob.as_mut().map(|b| b as *const CRYPT_INTEGER_BLOB),
            None,
            None,
            0,
            &mut out_blob,
        )
    };
    if let Err(e) = ok {
        return Err(Win32Error::DpapiProtect(e.to_string()));
    }

    let result = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        let _ = LocalFree(Some(HLOCAL(out_blob.pbData as *mut _)));
        vec
    };
    Ok(result)
}

/// 使用 Windows DPAPI 解密数据，字节级兼容 .NET `ProtectedData.Unprotect`。
pub fn dpapi_unprotect(
    cipher: &[u8],
    entropy: Option<&[u8]>,
    local_machine: bool,
) -> Result<Vec<u8>, Win32Error> {
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut entropy_blob = entropy.map(|e| CRYPT_INTEGER_BLOB {
        cbData: e.len() as u32,
        pbData: e.as_ptr() as *mut u8,
    });
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    let flags = if local_machine { CRYPTPROTECT_LOCAL_MACHINE } else { 0 };

    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            entropy_blob.as_mut().map(|b| b as *const CRYPT_INTEGER_BLOB),
            None,
            None,
            flags,
            &mut out_blob,
        )
    };
    if let Err(e) = ok {
        return Err(Win32Error::DpapiUnprotect(e.to_string()));
    }

    let result = unsafe {
        let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let vec = slice.to_vec();
        let _ = LocalFree(Some(HLOCAL(out_blob.pbData as *mut _)));
        vec
    };
    Ok(result)
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl MonitorRect {
    pub fn width(&self) -> u32 {
        (self.right - self.left).max(0) as u32
    }
    pub fn height(&self) -> u32 {
        (self.bottom - self.top).max(0) as u32
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorMetrics {
    pub bounds: MonitorRect,
    pub working_area: MonitorRect,
    pub dpi_scale_x: f64,
    pub dpi_scale_y: f64,
}

/// 播放系统意外断线提示音（不引入音频库，直接调用 Win32 MessageBeep）。
pub fn play_disconnect_sound() {
    unsafe {
        let _ = MessageBeep(MB_ICONEXCLAMATION);
    }
}

/// 兜底逃生舱：通过系统原生 `mstsc.exe` 外部打开指定 `.rdp` 文件或主机地址（§7 风险预案）。
pub fn launch_external_mstsc(rdp_file_or_host: &str, is_file: bool) -> Result<(), std::io::Error> {
    let mut cmd = std::process::Command::new("mstsc.exe");
    if is_file {
        cmd.arg(rdp_file_or_host);
    } else {
        cmd.arg(format!("/v:{rdp_file_or_host}"));
    }
    cmd.spawn()?;
    Ok(())
}

/// 红线 #13：将目标 RDP 桌面分辨率夹紧到 MS-RDPEDISP 合法区间 [200..=8192]，宽度 4 像素对齐、高度偶数对齐。
pub fn normalize_rdp_size(raw_w: u32, raw_h: u32) -> (u32, u32) {
    let w = raw_w.clamp(200, 8192) & !3;
    let h = raw_h.clamp(200, 8192) & !1;
    (w, h)
}

/// 在 Per-Monitor V2 线程上下文中查询指定 HWND 的真实物理外框矩形。
pub fn window_rect_from_hwnd(raw_hwnd: isize) -> Option<MonitorRect> {
    if raw_hwnd == 0 {
        return None;
    }
    run_per_monitor_aware(|| unsafe {
        let mut rc = RECT::default();
        if GetWindowRect(HWND(raw_hwnd as *mut _), &mut rc).is_ok() {
            Some(MonitorRect {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            })
        } else {
            None
        }
    })
}

/// 查询指定 HWND 当前在 Win32 层是否处于最大化状态 (`IsZoomed`)。
pub fn is_window_maximized_hwnd(raw_hwnd: isize) -> bool {
    if raw_hwnd == 0 {
        return false;
    }
    unsafe { IsZoomed(HWND(raw_hwnd as *mut _)).as_bool() }
}

/// 在 Per-Monitor V2 线程上下文中以同步 `SetWindowPos` 精确设置窗口物理坐标与尺寸（不带 `SWP_ASYNCWINDOWPOS`，
/// 杜绝多屏全屏切换时的异步竞态与 DPI 偏移）。
pub fn set_window_rect_sync(
    raw_hwnd: isize,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    activate: bool,
) -> bool {
    if raw_hwnd == 0 || width <= 0 || height <= 0 {
        return false;
    }
    run_per_monitor_aware(|| unsafe {
        let mut flags = SWP_NOZORDER | SWP_FRAMECHANGED;
        if !activate {
            flags |= SWP_NOACTIVATE;
        }
        SetWindowPos(
            HWND(raw_hwnd as *mut _),
            None,
            left,
            top,
            width,
            height,
            flags,
        )
        .is_ok()
    })
}

/// 计算一个 100% 落入 `container` 内部的安全居中矩形，确保 `MonitorFromWindow` 必锁定在目标显示器上
/// （兼容左侧负坐标副屏、上下拼接屏、以及分辨率小于原窗口尺寸的副屏）。
pub fn compute_centered_interior_rect(
    container: MonitorRect,
    desired_w: i32,
    desired_h: i32,
) -> (i32, i32, i32, i32) {
    let cw = container.width() as i32;
    let ch = container.height() as i32;
    if cw <= 0 || ch <= 0 {
        return (container.left, container.top, desired_w.max(320), desired_h.max(240));
    }
    let margin_x = (cw / 16).clamp(16, 80).min(cw / 4);
    let margin_y = (ch / 16).clamp(16, 60).min(ch / 4);
    let max_w = (cw - margin_x * 2).max(cw.min(320));
    let max_h = (ch - margin_y * 2).max(ch.min(240));
    let w = desired_w.clamp(cw.min(320), max_w);
    let h = desired_h.clamp(ch.min(240), max_h);
    let left = container.left + ((cw - w) / 2).max(0);
    let top = container.top + ((ch - h) / 2).max(0);
    (left, top, w, h)
}

/// 在 Per-Monitor V2 线程上下文中查询指定 HWND 所在显示器的真实物理像素与 DPI。
pub fn monitor_from_hwnd(raw_hwnd: isize) -> Option<MonitorMetrics> {
    run_per_monitor_aware(|| unsafe {
        let hmon = if raw_hwnd == 0 {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        } else {
            MonitorFromWindow(HWND(raw_hwnd as *mut _), MONITOR_DEFAULTTONEAREST)
        };
        query_monitor(hmon)
    })
}

pub fn get_all_monitors() -> Vec<MonitorMetrics> {
    run_per_monitor_aware(|| {
        let mut list: Vec<MonitorMetrics> = Vec::new();
        unsafe extern "system" fn enum_proc(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut windows::Win32::Foundation::RECT,
            lparam: windows::Win32::Foundation::LPARAM,
        ) -> windows::core::BOOL {
            let out = unsafe { &mut *(lparam.0 as *mut Vec<MonitorMetrics>) };
            if let Some(m) = unsafe { query_monitor(hmon) } {
                out.push(m);
            }
            windows::core::BOOL(1)
        }
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_proc),
                windows::Win32::Foundation::LPARAM(&mut list as *mut _ as isize),
            );
        }
        list
    })
}

fn run_per_monitor_aware<T>(f: impl FnOnce() -> T) -> T {
    let prev = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let out = f();
    if !prev.0.is_null() {
        unsafe {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
    }
    out
}

unsafe fn query_monitor(hmon: HMONITOR) -> Option<MonitorMetrics> {
    if hmon.0.is_null() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(hmon, &mut info).as_bool() } {
        return None;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let scale_x = if dpi_x > 0 { dpi_x as f64 / 96.0 } else { 1.0 };
    let scale_y = if dpi_y > 0 { dpi_y as f64 / 96.0 } else { 1.0 };

    Some(MonitorMetrics {
        bounds: MonitorRect {
            left: info.rcMonitor.left,
            top: info.rcMonitor.top,
            right: info.rcMonitor.right,
            bottom: info.rcMonitor.bottom,
        },
        working_area: MonitorRect {
            left: info.rcWork.left,
            top: info.rcWork.top,
            right: info.rcWork.right,
            bottom: info.rcWork.bottom,
        },
        dpi_scale_x: scale_x,
        dpi_scale_y: scale_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_interior_rect_stays_strictly_inside_secondary_and_negative_monitors() {
        // 左侧负坐标副屏 (-1920..0, 0..1080)
        let left_mon = MonitorRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let (x, y, w, h) = compute_centered_interior_rect(left_mon, 2560, 1440);
        assert!(x >= left_mon.left && x + w <= left_mon.right);
        assert!(y >= left_mon.top && y + h <= left_mon.bottom);

        // 右侧较小副屏 (2560..3840, 0..720)
        let right_small = MonitorRect {
            left: 2560,
            top: 0,
            right: 3840,
            bottom: 720,
        };
        let (x2, y2, w2, h2) = compute_centered_interior_rect(right_small, 1920, 1080);
        assert!(x2 >= right_small.left && x2 + w2 <= right_small.right);
        assert!(y2 >= right_small.top && y2 + h2 <= right_small.bottom);
    }
}
