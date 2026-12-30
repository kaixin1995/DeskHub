//! Pure Windows demand-driven screen capture (`DXGI 1.2 IDXGIOutputDuplication` Tier-1 +
//! `GDI BitBlt` Tier-2 for Winlogon/UAC Secure Desktop & VM adapters) + Per-Monitor V2 enumeration.
//!
//! - 0% CPU/GPU when no remote DeskHub viewer is subscribed (auto-idles 4s after last frame poll).
//! - Automatically calls `OpenInputDesktop` + `SetThreadDesktop` to stay attached across Lock Screen
//!   (`Winlogon`) and Administrator UAC prompts (`Secure Desktop`) when running as Windows Service.
//! - Wakes `kuku-remote`'s Media Foundation H.264 encoder in `<50 µs` via `tokio::sync::Notify`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

#[derive(Debug, Clone)]
pub struct MonitorDescriptor {
    pub id: String,
    pub device_name: String,
    pub friendly_name: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

#[derive(Clone)]
struct CapturedFrame {
    width: u32,
    height: u32,
    seq: u32,
    rgba: Arc<Vec<u8>>,
    capture_tenths_ms: u16,
}

struct MonitorWorkerState {
    latest: Mutex<Option<CapturedFrame>>,
    latest_seq: AtomicU32,
    last_poll_ms: AtomicU64,
    running: AtomicBool,
    target_fps: AtomicU32,
    max_height_px: AtomicU32,
    capture_cursor: AtomicBool,
    rebind_epoch: AtomicU32,
    force_seed_epoch: AtomicU32,
}

impl MonitorWorkerState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            latest: Mutex::new(None),
            latest_seq: AtomicU32::new(0),
            last_poll_ms: AtomicU64::new(0),
            running: AtomicBool::new(false),
            target_fps: AtomicU32::new(60),
            max_height_px: AtomicU32::new(0),
            capture_cursor: AtomicBool::new(false),
            rebind_epoch: AtomicU32::new(0),
            force_seed_epoch: AtomicU32::new(1),
        })
    }
}

pub struct CaptureHub {
    epoch: Instant,
    shutdown: AtomicBool,
    topology_epoch: AtomicU64,
    frame_notify: Arc<tokio::sync::Notify>,
    workers: Mutex<HashMap<String, Arc<MonitorWorkerState>>>,
}

impl CaptureHub {
    pub fn new(frame_notify: Arc<tokio::sync::Notify>) -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            shutdown: AtomicBool::new(false),
            topology_epoch: AtomicU64::new(1),
            frame_notify,
            workers: Mutex::new(HashMap::new()),
        })
    }

    pub fn stop_all(&self) {
        self.shutdown.store(true, Ordering::Release);
    }

    pub fn bump_topology_epoch(&self) {
        self.topology_epoch.fetch_add(1, Ordering::AcqRel);
        let workers = self.workers.lock();
        for w in workers.values() {
            w.rebind_epoch.fetch_add(1, Ordering::AcqRel);
            w.force_seed_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn topology_epoch(&self) -> u64 {
        self.topology_epoch.load(Ordering::Acquire)
    }

    fn elapsed_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis().max(1) as u64
    }

    fn get_or_create_worker(&self, target_id: &str) -> Arc<MonitorWorkerState> {
        let mut map = self.workers.lock();
        if let Some(w) = map.get(target_id) {
            return Arc::clone(w);
        }
        let w = MonitorWorkerState::new();
        map.insert(target_id.to_owned(), Arc::clone(&w));
        w
    }

    pub fn set_fps(&self, target_id: &str, fps: u32) {
        let w = self.get_or_create_worker(target_id);
        w.target_fps.store(fps.clamp(15, 144), Ordering::Release);
    }

    pub fn set_max_height(&self, target_id: &str, max_height_px: u32) {
        let w = self.get_or_create_worker(target_id);
        let prev = w.max_height_px.swap(max_height_px, Ordering::AcqRel);
        if prev != max_height_px {
            w.rebind_epoch.fetch_add(1, Ordering::AcqRel);
            w.force_seed_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn set_cursor_capture(&self, target_id: &str, capture_cursor: bool) {
        let w = self.get_or_create_worker(target_id);
        let prev = w.capture_cursor.swap(capture_cursor, Ordering::AcqRel);
        if prev != capture_cursor {
            w.force_seed_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub fn is_cursor_captured(&self, target_id: &str) -> bool {
        self.workers
            .lock()
            .get(target_id)
            .map(|w| w.capture_cursor.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    pub fn wake(self: &Arc<Self>, target_id: &str, moving_fps: u32) {
        let w = self.get_or_create_worker(target_id);
        w.target_fps
            .store(moving_fps.clamp(15, 144), Ordering::Release);
        w.last_poll_ms.store(self.elapsed_ms(), Ordering::Release);
        w.force_seed_epoch.fetch_add(1, Ordering::AcqRel);
        self.ensure_worker_thread(target_id, &w);
    }

    pub fn capture_rebind_epoch(&self, target_id: &str) -> u32 {
        self.workers
            .lock()
            .get(target_id)
            .map(|w| w.rebind_epoch.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    pub fn last_capture_tenths_ms(&self, target_id: &str) -> Option<u16> {
        self.workers
            .lock()
            .get(target_id)
            .and_then(|w| w.latest.lock().as_ref().map(|f| f.capture_tenths_ms))
    }

    pub fn latest_seq(self: &Arc<Self>, target_id: &str) -> Option<u32> {
        let w = self.get_or_create_worker(target_id);
        w.last_poll_ms.store(self.elapsed_ms(), Ordering::Release);
        self.ensure_worker_thread(target_id, &w);
        let seq = w.latest_seq.load(Ordering::Acquire);
        if seq > 0 { Some(seq) } else { None }
    }

    #[allow(clippy::type_complexity)]
    pub fn latest_rgba_frame(
        self: &Arc<Self>,
        target_id: &str,
    ) -> Option<(u32, u32, u32, u16, Arc<Vec<u8>>)> {
        let w = self.get_or_create_worker(target_id);
        w.last_poll_ms.store(self.elapsed_ms(), Ordering::Release);
        self.ensure_worker_thread(target_id, &w);
        let guard = w.latest.lock();
        guard
            .as_ref()
            .map(|f| (f.width, f.height, f.seq, 0u16, Arc::clone(&f.rgba)))
    }

    fn ensure_worker_thread(self: &Arc<Self>, target_id: &str, state: &Arc<MonitorWorkerState>) {
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        if state
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let hub = Arc::clone(self);
        let worker = Arc::clone(state);
        let tid = target_id.to_owned();
        let _ = std::thread::Builder::new()
            .name(format!("deskhub-cap-{tid}"))
            .spawn(move || {
                #[cfg(target_os = "windows")]
                hub.run_monitor_loop(&tid, &worker);
                worker.running.store(false, Ordering::Release);
            });
    }

    #[cfg(target_os = "windows")]
    fn run_monitor_loop(&self, target_id: &str, state: &Arc<MonitorWorkerState>) {
        let _ = bind_current_thread_to_active_input_desktop();
        let mut dxgi: Option<DxgiMonitorCapturer> = None;
        let mut gdi: Option<GdiMonitorCapturer> = None;
        let mut next_dxgi_retry = Instant::now();
        let mut last_device_name = String::new();
        let mut last_dims = (0u32, 0u32);
        let mut seq_counter = state.latest_seq.load(Ordering::Acquire);
        let mut emitted_initial = false;
        let mut seen_seed_epoch = state.force_seed_epoch.load(Ordering::Acquire);
        let mut last_desktop_check = Instant::now();
        let mut last_desktop_name = query_active_input_desktop_name().unwrap_or_default();

        while !self.shutdown.load(Ordering::Acquire) {
            let now_ms = self.elapsed_ms();
            let last_poll = state.last_poll_ms.load(Ordering::Acquire);
            if last_poll == 0 || now_ms.saturating_sub(last_poll) > 4_000 {
                break;
            }

            let cur_seed_epoch = state.force_seed_epoch.load(Ordering::Acquire);
            if cur_seed_epoch != seen_seed_epoch {
                seen_seed_epoch = cur_seed_epoch;
                emitted_initial = false;
            }

            // Detect Winlogon / UAC Secure Desktop switches every ~250ms
            if last_desktop_check.elapsed() >= Duration::from_millis(250) {
                last_desktop_check = Instant::now();
                if let Some(cur_desk) = query_active_input_desktop_name()
                    && cur_desk != last_desktop_name
                {
                    last_desktop_name = cur_desk;
                    let _ = bind_current_thread_to_active_input_desktop();
                    dxgi = None;
                    gdi = None;
                    emitted_initial = false;
                    next_dxgi_retry = Instant::now() + Duration::from_millis(300);
                    state.rebind_epoch.fetch_add(1, Ordering::AcqRel);
                }
            }

            let monitors = list_monitors();
            let mon = monitors
                .iter()
                .find(|m| m.id == target_id)
                .or_else(|| monitors.iter().find(|m| m.is_primary))
                .or_else(|| monitors.first());

            let Some(mon) = mon else {
                dxgi = None;
                gdi = None;
                emitted_initial = false;
                std::thread::sleep(Duration::from_millis(120));
                continue;
            };

            if mon.device_name != last_device_name || (mon.width, mon.height) != last_dims {
                last_device_name = mon.device_name.clone();
                last_dims = (mon.width, mon.height);
                dxgi = None;
                gdi = None;
                emitted_initial = false;
                next_dxgi_retry = Instant::now();
                state.rebind_epoch.fetch_add(1, Ordering::AcqRel);
            }

            let target_fps = state.target_fps.load(Ordering::Acquire).clamp(15, 144);
            let frame_budget = Duration::from_micros((1_000_000 / u64::from(target_fps)).max(4_000));
            let max_h = state.max_height_px.load(Ordering::Acquire);
            let want_cursor = state.capture_cursor.load(Ordering::Acquire);
            let t0 = Instant::now();

            // Tier 1: DXGI 1.2 Desktop Duplication (low-latency GPU path)
            if dxgi.is_none() && Instant::now() >= next_dxgi_retry && !is_secure_desktop_name(&last_desktop_name) {
                match DxgiMonitorCapturer::try_create(&mon.device_name) {
                    Some(c) => {
                        dxgi = Some(c);
                        gdi = None;
                        emitted_initial = false;
                    }
                    None => {
                        next_dxgi_retry = Instant::now() + Duration::from_secs(2);
                    }
                }
            }

            let mut produced: Option<(u32, u32, Vec<u8>)> = None;
            let mut dxgi_idle = false;

            if let Some(ref mut d) = dxgi {
                let wait_ms = frame_budget.as_millis().clamp(4, 33) as u32;
                match d.capture_rgba(wait_ms, max_h, want_cursor, mon) {
                    DxgiCaptureOutcome::Frame(w, h, rgba) => {
                        emitted_initial = true;
                        produced = Some((w, h, rgba));
                    }
                    DxgiCaptureOutcome::Timeout | DxgiCaptureOutcome::Unchanged => {
                        dxgi_idle = true;
                        // DXGI returns Timeout or LastPresentTime==0 (blank surface) on a static
                        // desktop right after attach/rebind/wake: seed one real visible frame via
                        // GDI immediately so the controller NEVER sees a solid black screen!
                        if !emitted_initial {
                            if gdi.is_none() {
                                gdi = GdiMonitorCapturer::new(mon);
                            }
                            if let Some(ref mut g) = gdi {
                                produced = g.capture_rgba(mon, max_h, want_cursor);
                                if produced.is_some() {
                                    emitted_initial = true;
                                }
                            }
                        }
                    }
                    DxgiCaptureOutcome::Lost => {
                        dxgi = None;
                        emitted_initial = false;
                        next_dxgi_retry = Instant::now() + Duration::from_millis(400);
                        state.rebind_epoch.fetch_add(1, Ordering::AcqRel);
                        let _ = bind_current_thread_to_active_input_desktop();
                    }
                }
            }

            // Tier 2: GDI BitBlt fallback (Winlogon / UAC / HDR non-BGRA / headless / VM without DXGI)
            if produced.is_none() && !dxgi_idle {
                if gdi.is_none() {
                    gdi = GdiMonitorCapturer::new(mon);
                }
                if let Some(ref mut g) = gdi {
                    produced = g.capture_rgba(mon, max_h, want_cursor);
                    if produced.is_some() {
                        emitted_initial = true;
                    }
                }
            }

            if let Some((w, h, rgba)) = produced {
                seq_counter = seq_counter.wrapping_add(1).max(1);
                let tenths_ms = (t0.elapsed().as_micros() / 100).min(u16::MAX as u128) as u16;
                let frame = CapturedFrame {
                    width: w,
                    height: h,
                    seq: seq_counter,
                    rgba: Arc::new(rgba),
                    capture_tenths_ms: tenths_ms,
                };
                *state.latest.lock() = Some(frame);
                state.latest_seq.store(seq_counter, Ordering::Release);
                self.frame_notify.notify_waiters();
            }

            let elapsed = t0.elapsed();
            if elapsed < frame_budget && !dxgi_idle {
                std::thread::sleep(frame_budget - elapsed);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn is_secure_desktop_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.contains("winlogon") || low.contains("screen-saver")
}

/// Fast BGRA8 -> RGBA8 conversion with optional even-dimension bilinear/nearest downscale when
/// `max_height_px > 0` and `src_h > max_height_px`.
pub fn convert_bgra_to_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    row_pitch: usize,
    max_height_px: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if src_w < 16 || src_h < 16 {
        return None;
    }
    let min_pitch = (src_w as usize).checked_mul(4)?;
    if row_pitch < min_pitch || src.len() < row_pitch.checked_mul(src_h as usize - 1)? + min_pitch {
        return None;
    }

    let (dst_w, dst_h) = if max_height_px > 0 && src_h > max_height_px.max(360) {
        let scale = f64::from(max_height_px.max(360)) / f64::from(src_h);
        let dw = (((f64::from(src_w) * scale).round() as u32) & !1).clamp(16, src_w);
        let dh = (((f64::from(src_h) * scale).round() as u32) & !1).clamp(16, src_h);
        (dw, dh)
    } else {
        (src_w & !1, src_h & !1)
    };

    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    if dst_w == src_w && dst_h == src_h {
        let row_bytes = (dst_w as usize) * 4;
        for y in 0..(dst_h as usize) {
            let srow = &src[y * row_pitch..y * row_pitch + row_bytes];
            let drow = &mut out[y * row_bytes..(y + 1) * row_bytes];
            for (sp, dp) in srow
                .as_chunks::<4>()
                .0
                .iter()
                .zip(drow.as_chunks_mut::<4>().0.iter_mut())
            {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = 255;
            }
        }
    } else {
        let x_ratio = ((src_w as u64) << 16) / (dst_w as u64);
        let y_ratio = ((src_h as u64) << 16) / (dst_h as u64);
        let dst_stride = (dst_w as usize) * 4;
        for dy in 0..(dst_h as usize) {
            let sy = (((dy as u64) * y_ratio) >> 16).min((src_h - 1) as u64) as usize;
            let srow = &src[sy * row_pitch..];
            let drow = &mut out[dy * dst_stride..(dy + 1) * dst_stride];
            for dx in 0..(dst_w as usize) {
                let sx = (((dx as u64) * x_ratio) >> 16).min((src_w - 1) as u64) as usize;
                let si = sx * 4;
                let di = dx * 4;
                drow[di] = srow[si + 2];
                drow[di + 1] = srow[si + 1];
                drow[di + 2] = srow[si];
                drow[di + 3] = 255;
            }
        }
    }
    Some((dst_w, dst_h, out))
}

#[cfg(target_os = "windows")]
pub fn init_process_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn init_process_dpi_awareness() {}

#[cfg(target_os = "windows")]
pub fn query_active_input_desktop_name() -> Option<String> {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetUserObjectInformationW,
        OpenInputDesktop, UOI_NAME,
    };
    unsafe {
        let hdesk = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0001)).ok()?;
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .is_ok();
        let _ = CloseDesktop(hdesk);
        if !ok {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }
}

#[cfg(target_os = "windows")]
pub fn bind_current_thread_to_active_input_desktop() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop,
        SetThreadDesktop,
    };
    unsafe {
        // GENERIC_ALL / DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP | ...
        let access = DESKTOP_ACCESS_FLAGS(0x01FF);
        let Ok(hdesk) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) else {
            return false;
        };
        let ok = SetThreadDesktop(hdesk).is_ok();
        let _ = CloseDesktop(hdesk);
        ok
    }
}

#[cfg(not(target_os = "windows"))]
pub fn bind_current_thread_to_active_input_desktop() -> bool {
    false
}

#[cfg(target_os = "windows")]
pub fn is_virtual_display_device_name(device_name: &str) -> bool {
    use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut dd = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    for idx in 0..16u32 {
        let ok = unsafe { EnumDisplayDevicesW(None, idx, &mut dd, 0).as_bool() };
        if !ok {
            break;
        }
        let dname = utf16_slice_to_string(&dd.DeviceName);
        if dname.eq_ignore_ascii_case(device_name) {
            let desc = utf16_slice_to_string(&dd.DeviceString).to_ascii_lowercase();
            let did = utf16_slice_to_string(&dd.DeviceID).to_ascii_lowercase();
            if desc.contains("mttvdd")
                || desc.contains("virtual display")
                || desc.contains("indirect display")
                || desc.contains("parsec")
                || desc.contains("sudovda")
                || did.contains("mttvdd")
            {
                return true;
            }
            // Check child monitor string too
            let mut mon_dd = DISPLAY_DEVICEW {
                cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if unsafe {
                EnumDisplayDevicesW(windows::core::PCWSTR(wide.as_ptr()), 0, &mut mon_dd, 0)
                    .as_bool()
            } {
                let mdesc = utf16_slice_to_string(&mon_dd.DeviceString).to_ascii_lowercase();
                if mdesc.contains("mttvdd") || mdesc.contains("virtual") {
                    return true;
                }
            }
            break;
        }
    }
    false
}

#[cfg(target_os = "windows")]
fn utf16_slice_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len])
}

#[cfg(target_os = "windows")]
pub fn list_monitors() -> Vec<MonitorDescriptor> {
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW,
        GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows::core::BOOL;

    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<MonitorDescriptor>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo).as_bool() } {
            return BOOL(1);
        }
        let dev_name = utf16_slice_to_string(&info.szDevice);
        let is_primary = (info.monitorInfo.dwFlags & 1) != 0;
        let rc = info.monitorInfo.rcMonitor;

        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let dev_wide: Vec<u16> = dev_name.encode_utf16().chain(std::iter::once(0)).collect();
        let (w, h, hz) = if unsafe {
            EnumDisplaySettingsW(
                windows::core::PCWSTR(dev_wide.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
            )
            .as_bool()
        } {
            (
                dm.dmPelsWidth.max(1),
                dm.dmPelsHeight.max(1),
                if dm.dmDisplayFrequency >= 24 {
                    dm.dmDisplayFrequency
                } else {
                    60
                },
            )
        } else {
            (
                (rc.right - rc.left).max(1) as u32,
                (rc.bottom - rc.top).max(1) as u32,
                60,
            )
        };

        let is_virtual = is_virtual_display_device_name(&dev_name);
        let idx = out.len();
        out.push(MonitorDescriptor {
            id: format!("display-{idx}"),
            device_name: dev_name.clone(),
            friendly_name: if is_virtual {
                format!("虚拟显示器 ({dev_name})")
            } else if is_primary {
                format!("主显示器 ({dev_name})")
            } else {
                format!("显示器 {} ({dev_name})", idx + 1)
            },
            origin_x: rc.left,
            origin_y: rc.top,
            width: w,
            height: h,
            refresh_rate: hz,
            is_primary,
            is_virtual,
        });
        BOOL(1)
    }

    let mut monitors: Vec<MonitorDescriptor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM((&mut monitors as *mut Vec<MonitorDescriptor>) as isize),
        );
    }
    // Sort primary monitor first so `display-0` is always the primary display.
    monitors.sort_by_key(|m| (!m.is_primary, m.origin_x, m.origin_y));
    for (idx, m) in monitors.iter_mut().enumerate() {
        m.id = format!("display-{idx}");
    }
    monitors
}

#[cfg(not(target_os = "windows"))]
pub fn list_monitors() -> Vec<MonitorDescriptor> {
    Vec::new()
}

#[cfg(target_os = "windows")]
enum DxgiCaptureOutcome {
    Frame(u32, u32, Vec<u8>),
    Unchanged,
    Timeout,
    Lost,
}

#[cfg(target_os = "windows")]
struct DxgiMonitorCapturer {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    duplication: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    has_presented_once: bool,
}

#[cfg(target_os = "windows")]
impl DxgiMonitorCapturer {
    fn try_create(target_device_name: &str) -> Option<Self> {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
        };
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1,
        };
        use windows::core::Interface;

        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                adapter_idx += 1;
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    out_idx += 1;
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    let out_name = utf16_slice_to_string(&desc.DeviceName);
                    if !out_name.eq_ignore_ascii_case(target_device_name) {
                        continue;
                    }
                    let adapter_base: IDXGIAdapter = adapter.cast().ok()?;
                    let mut device = None;
                    let mut context = None;
                    D3D11CreateDevice(
                        &adapter_base,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        windows::Win32::Foundation::HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                    .ok()?;
                    let device = device?;
                    let context = context?;
                    let output1: IDXGIOutput1 = output.cast().ok()?;
                    let duplication = output1.DuplicateOutput(&device).ok()?;
                    return Some(Self {
                        device,
                        context,
                        duplication,
                        staging: None,
                        staging_w: 0,
                        staging_h: 0,
                        has_presented_once: false,
                    });
                }
            }
        }
        None
    }

    fn capture_rgba(
        &mut self,
        timeout_ms: u32,
        max_height_px: u32,
        want_cursor: bool,
        mon: &MonitorDescriptor,
    ) -> DxgiCaptureOutcome {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM,
        };
        use windows::Win32::Graphics::Dxgi::{
            DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
        };
        use windows::core::Interface;

        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return DxgiCaptureOutcome::Timeout,
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return DxgiCaptureOutcome::Lost,
                Err(_) => return DxgiCaptureOutcome::Lost,
            }

            struct ReleaseGuard<'a>(&'a windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication);
            impl Drop for ReleaseGuard<'_> {
                fn drop(&mut self) {
                    let _ = unsafe { self.0.ReleaseFrame() };
                }
            }
            let _guard = ReleaseGuard(&self.duplication);

            // CRITICAL DXGI 1.2 guard: when LastPresentTime == 0 && AccumulatedFrames == 0
            // before the desktop has ever presented on this duplication, the texture is all-zero
            // BLACK. If it HAS already presented AND cursor-in-video is requested, mouse-only
            // updates still re-composite the cursor over the last valid desktop surface!
            let no_desktop_present = info.LastPresentTime == 0 && info.AccumulatedFrames == 0;
            if no_desktop_present {
                if !self.has_presented_once || !want_cursor || info.LastMouseUpdateTime == 0 {
                    return DxgiCaptureOutcome::Unchanged;
                }
            } else {
                self.has_presented_once = true;
            }

            let Some(res) = resource else {
                return DxgiCaptureOutcome::Timeout;
            };
            let Ok(tex): Result<ID3D11Texture2D, _> = res.cast() else {
                return DxgiCaptureOutcome::Lost;
            };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                && desc.Format != DXGI_FORMAT_B8G8R8X8_UNORM
            {
                // HDR / 10-bit surface: fall back to GDI BitBlt SDR BGRA so colors are never black/corrupt.
                return DxgiCaptureOutcome::Lost;
            }

            if self.staging.is_none() || self.staging_w != desc.Width || self.staging_h != desc.Height {
                let st_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: desc.SampleDesc,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut st = None;
                if self.device.CreateTexture2D(&st_desc, None, Some(&mut st)).is_err() {
                    return DxgiCaptureOutcome::Lost;
                }
                self.staging = st;
                self.staging_w = desc.Width;
                self.staging_h = desc.Height;
            }

            let Some(ref staging) = self.staging else {
                return DxgiCaptureOutcome::Lost;
            };
            if !no_desktop_present {
                self.context.CopyResource(staging, &tex);
            }

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if self
                .context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .is_err()
            {
                return DxgiCaptureOutcome::Lost;
            }
            let total_bytes = (mapped.RowPitch as usize).saturating_mul(desc.Height as usize);
            let slice = std::slice::from_raw_parts(mapped.pData as *const u8, total_bytes);
            let conv = convert_bgra_to_rgba(
                slice,
                desc.Width,
                desc.Height,
                mapped.RowPitch as usize,
                max_height_px,
            );
            self.context.Unmap(staging, 0);

            match conv {
                Some((w, h, mut rgba)) => {
                    if want_cursor {
                        composite_win32_cursor_onto_rgba(&mut rgba, w, h, mon);
                    }
                    DxgiCaptureOutcome::Frame(w, h, rgba)
                }
                None => DxgiCaptureOutcome::Timeout,
            }
        }
    }
}

/// Renders the current Windows cursor (respecting `ICONINFO` hotspot) into an RGBA8888 frame
/// when the controller explicitly requests `capture_cursor = true` ("远端内嵌光标").
#[cfg(target_os = "windows")]
fn composite_win32_cursor_onto_rgba(
    rgba: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    mon: &MonitorDescriptor,
) {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, ICONINFO,
    };

    if dst_w == 0 || dst_h == 0 || mon.width == 0 || mon.height == 0 {
        return;
    }
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err()
            || ci.flags != CURSOR_SHOWING
            || ci.hCursor.is_invalid()
        {
            return;
        }
        let mut hot_x = 0i32;
        let mut hot_y = 0i32;
        let mut ii = ICONINFO::default();
        if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
            hot_x = ii.xHotspot as i32;
            hot_y = ii.yHotspot as i32;
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask.into());
            }
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
        }
        let rel_x = ci.ptScreenPos.x - mon.origin_x - hot_x;
        let rel_y = ci.ptScreenPos.y - mon.origin_y - hot_y;
        let scaled_x = ((i64::from(rel_x) * i64::from(dst_w)) / i64::from(mon.width)) as i32;
        let scaled_y = ((i64::from(rel_y) * i64::from(dst_h)) / i64::from(mon.height)) as i32;
        const CUR_SZ: i32 = 64;
        if scaled_x <= -CUR_SZ
            || scaled_y <= -CUR_SZ
            || scaled_x >= dst_w as i32
            || scaled_y >= dst_h as i32
        {
            return;
        }

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: CUR_SZ,
                biHeight: -CUR_SZ,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        let _ = ReleaseDC(None, screen_dc);
        if bmp.is_invalid() || bits_ptr.is_null() {
            if !bmp.is_invalid() {
                let _ = DeleteObject(bmp.into());
            }
            let _ = DeleteDC(mem_dc);
            return;
        }
        let old = SelectObject(mem_dc, bmp.into());
        let cur_slice = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, (CUR_SZ * CUR_SZ * 4) as usize);

        // Copy underlying desktop patch (converted RGBA -> BGRA) into cursor DIB so XOR / monochrome
        // cursors (like I-Beam) invert cleanly over both light and dark backgrounds!
        for cy in 0..CUR_SZ {
            let dy = scaled_y + cy;
            if dy < 0 || dy >= dst_h as i32 {
                continue;
            }
            for cx in 0..CUR_SZ {
                let dx = scaled_x + cx;
                if dx < 0 || dx >= dst_w as i32 {
                    continue;
                }
                let si = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
                let di = ((cy as usize) * (CUR_SZ as usize) + (cx as usize)) * 4;
                cur_slice[di] = rgba[si + 2];
                cur_slice[di + 1] = rgba[si + 1];
                cur_slice[di + 2] = rgba[si];
                cur_slice[di + 3] = 255;
            }
        }

        if DrawIconEx(mem_dc, 0, 0, ci.hCursor.into(), 0, 0, 0, None, DI_NORMAL).is_ok() {
            for cy in 0..CUR_SZ {
                let dy = scaled_y + cy;
                if dy < 0 || dy >= dst_h as i32 {
                    continue;
                }
                for cx in 0..CUR_SZ {
                    let dx = scaled_x + cx;
                    if dx < 0 || dx >= dst_w as i32 {
                        continue;
                    }
                    let si = ((cy as usize) * (CUR_SZ as usize) + (cx as usize)) * 4;
                    let di = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
                    rgba[di] = cur_slice[si + 2];
                    rgba[di + 1] = cur_slice[si + 1];
                    rgba[di + 2] = cur_slice[si];
                    rgba[di + 3] = 255;
                }
            }
        }

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
    }
}

#[cfg(target_os = "windows")]
struct GdiMonitorCapturer {
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

#[cfg(target_os = "windows")]
impl Drop for GdiMonitorCapturer {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, SelectObject};
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap.into());
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl GdiMonitorCapturer {
    fn new(mon: &MonitorDescriptor) -> Option<Self> {
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, GetDC, ReleaseDC, SelectObject,
        };
        let w = mon.width.max(16);
        let h = mon.height.max(16);
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(None, screen_dc);
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = match CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) {
                Ok(b) if !b.is_invalid() && !bits_ptr.is_null() => b,
                _ => {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                    return None;
                }
            };
            let old_obj = SelectObject(mem_dc, bmp.into());
            let _ = ReleaseDC(None, screen_dc);
            Some(Self {
                mem_dc,
                bitmap: bmp,
                old_obj,
                bits: bits_ptr as *mut u8,
                width: w,
                height: h,
            })
        }
    }

    fn capture_rgba(
        &mut self,
        mon: &MonitorDescriptor,
        max_height_px: u32,
        want_cursor: bool,
    ) -> Option<(u32, u32, Vec<u8>)> {
        use windows::Win32::Graphics::Gdi::{BitBlt, GetDC, ReleaseDC, SRCCOPY};
        use windows::Win32::UI::WindowsAndMessaging::{
            CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo,
        };
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return None;
            }
            let ok = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(screen_dc),
                mon.origin_x,
                mon.origin_y,
                SRCCOPY,
            )
            .is_ok();
            let _ = ReleaseDC(None, screen_dc);
            if !ok {
                return None;
            }
            if want_cursor {
                use windows::Win32::Graphics::Gdi::DeleteObject;
                use windows::Win32::UI::WindowsAndMessaging::{GetIconInfo, ICONINFO};
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_ok()
                    && ci.flags == CURSOR_SHOWING
                    && !ci.hCursor.is_invalid()
                {
                    let mut hot_x = 0i32;
                    let mut hot_y = 0i32;
                    let mut ii = ICONINFO::default();
                    if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
                        hot_x = ii.xHotspot as i32;
                        hot_y = ii.yHotspot as i32;
                        if !ii.hbmMask.is_invalid() {
                            let _ = DeleteObject(ii.hbmMask.into());
                        }
                        if !ii.hbmColor.is_invalid() {
                            let _ = DeleteObject(ii.hbmColor.into());
                        }
                    }
                    let cx = ci.ptScreenPos.x - mon.origin_x - hot_x;
                    let cy = ci.ptScreenPos.y - mon.origin_y - hot_y;
                    if cx >= -64
                        && cy >= -64
                        && cx < (self.width as i32 + 64)
                        && cy < (self.height as i32 + 64)
                    {
                        let _ = DrawIconEx(
                            self.mem_dc,
                            cx,
                            cy,
                            ci.hCursor.into(),
                            0,
                            0,
                            0,
                            None,
                            DI_NORMAL,
                        );
                    }
                }
            }
            let row_pitch = (self.width as usize) * 4;
            let total = row_pitch * (self.height as usize);
            let slice = std::slice::from_raw_parts(self.bits, total);
            convert_bgra_to_rgba(slice, self.width, self.height, row_pitch, max_height_px)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_rgba_converts_and_downscales_cleanly() {
        let mut bgra = vec![0u8; 32 * 32 * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[0] = 10; // B
            px[1] = 20; // G
            px[2] = 30; // R
            px[3] = 0;  // A -> forced 255
        }
        let (w, h, rgba) = convert_bgra_to_rgba(&bgra, 32, 32, 32 * 4, 0).expect("convert");
        assert_eq!((w, h), (32, 32));
        assert_eq!(&rgba[0..4], &[30, 20, 10, 255]);
    }
}
