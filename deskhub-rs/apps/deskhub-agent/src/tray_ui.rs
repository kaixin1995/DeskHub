//! Pure Native Win32 System Tray (`Shell_NotifyIconW`) + High-DPI Native Win32 Settings Window.
//!
//! Zero WebView2, zero Electron, zero Tauri: starts instantaneously, uses < 10 MB RAM, and
//! seamlessly supports both User-Mode direct hosting and Windows Service Companion management.

use std::path::PathBuf;

#[cfg(not(target_os = "windows"))]
pub fn run_native_tray_app(_data_dir: PathBuf, _start_hidden: bool) -> Result<(), String> {
    Err("桌面托盘 UI 仅支持 Windows 平台".into())
}

#[cfg(target_os = "windows")]
pub fn run_native_tray_app(data_dir: PathBuf, start_hidden: bool) -> Result<(), String> {
    win_ui::run(data_dir, start_hidden)
}

#[cfg(target_os = "windows")]
mod win_ui {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::Arc;

    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLOR_BTNFACE, CreateBitmap, CreateDIBSection,
        CreateFontW, DIB_RGB_COLORS, DeleteObject, GetSysColorBrush, HFONT, HGDIOBJ,
        CLEARTYPE_QUALITY, DEFAULT_CHARSET, DEFAULT_PITCH, FF_SWISS, FW_NORMAL, FW_SEMIBOLD,
        OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_GROUPBOX, BS_PUSHBUTTON,
        CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DestroyIcon, DestroyMenu,
        DestroyWindow, DefWindowProcW, DispatchMessageW, ES_AUTOHSCROLL, ES_NUMBER, ES_READONLY,
        GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW,
        GetWindowTextW, HICON, ICONINFO, IDC_ARROW, IDOK, LoadCursorW, MB_ICONERROR,
        MB_ICONINFORMATION, MB_OK, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, MessageBoxW,
        PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE,
        SW_SHOW, SendMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos,
        SetWindowTextW, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON,
        TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
        WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_SETFONT,
        WM_TIMER, WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_MINIMIZEBOX,
        WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, GetSystemMetrics, SWP_NOZORDER,
        KillTimer,
    };
    use windows::core::PCWSTR;

    use crate::backend::AgentRuntime;
    use crate::clipboard;
    use crate::config::{
        AGENT_VERSION, AgentConfig, SYSTEM_DATA_DIR, generate_random_pin, load_or_create_identity,
        load_or_init_config, save_config,
    };
    use crate::service;

    const WM_TRAY_CALLBACK: u32 = WM_APP + 10;
    const TRAY_UID: u32 = 1001;
    const TIMER_REFRESH_ID: usize = 2001;

    // Control IDs
    const IDC_PEER_CODE: i32 = 101;
    const IDC_BTN_COPY_CODE: i32 = 102;
    const IDC_LAN_ADDR: i32 = 103;
    const IDC_BTN_COPY_LAN: i32 = 104;
    const IDC_FINGERPRINT: i32 = 105;
    const IDC_LIVE_STATUS: i32 = 106;

    const IDC_EDIT_NAME: i32 = 110;
    const IDC_EDIT_PORT: i32 = 111;
    const IDC_EDIT_PIN: i32 = 112;
    const IDC_BTN_REGEN_PIN: i32 = 113;
    const IDC_BTN_COPY_PIN: i32 = 114;
    const IDC_CHK_DISCOVERY: i32 = 115;
    const IDC_CHK_LAN_ONLY: i32 = 116;
    const IDC_CHK_AUDIO: i32 = 117;
    const IDC_CHK_AUTO_VDD: i32 = 118;

    const IDC_CHK_RELAY: i32 = 120;
    const IDC_EDIT_RELAY_URL: i32 = 121;
    const IDC_EDIT_RELAY_KEY: i32 = 122;
    const IDC_EDIT_RELAY_PUBKEY: i32 = 123;

    const IDC_SVC_STATUS_LABEL: i32 = 130;
    const IDC_BTN_SVC_INSTALL: i32 = 131;
    const IDC_BTN_SVC_UNINSTALL: i32 = 132;

    const IDC_BTN_KICK_ALL: i32 = 140;
    const IDC_BTN_SAVE: i32 = 141;
    const IDC_BTN_HIDE: i32 = 142;

    // Tray Menu IDs
    const IDM_OPEN: usize = 3001;
    const IDM_COPY_LAN: usize = 3002;
    const IDM_COPY_CODE: usize = 3003;
    const IDM_COPY_PIN: usize = 3004;
    const IDM_KICK_ALL: usize = 3005;
    const IDM_SVC_TOGGLE: usize = 3006;
    const IDM_EXIT: usize = 3007;

    const BST_CHECKED: usize = 1;
    const BST_UNCHECKED: usize = 0;

    fn encode_w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct UiControls {
        peer_code: HWND,
        lan_addr: HWND,
        fingerprint: HWND,
        live_status: HWND,
        edit_name: HWND,
        edit_port: HWND,
        edit_pin: HWND,
        chk_discovery: HWND,
        chk_lan_only: HWND,
        chk_audio: HWND,
        chk_auto_vdd: HWND,
        chk_relay: HWND,
        edit_relay_url: HWND,
        edit_relay_key: HWND,
        edit_relay_pubkey: HWND,
        svc_status_label: HWND,
    }

    struct AppUiState {
        hwnd: HWND,
        tray_icon: HICON,
        font_regular: HFONT,
        font_bold: HFONT,
        data_dir: PathBuf,
        service_companion_mode: bool,
        _tokio_rt: Option<tokio::runtime::Runtime>,
        runtime: Option<Arc<AgentRuntime>>,
        controls: Option<UiControls>,
    }

    impl AppUiState {
        fn current_config(&self) -> AgentConfig {
            if let Some(ref rt) = self.runtime {
                return rt.config_snapshot();
            }
            load_or_init_config(&self.data_dir).unwrap_or_else(|_| AgentConfig::generate_default())
        }

        fn primary_lan_addr(&self) -> String {
            if let Some(ref rt) = self.runtime {
                return rt
                    .local_lan_endpoints()
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| format!("127.0.0.1:{}", rt.bound_port()));
            }
            let cfg = self.current_config();
            kuku_remote::detect_local_lan_ips(cfg.listen_port)
                .into_iter()
                .next()
                .unwrap_or_else(|| format!("127.0.0.1:{}", cfg.listen_port))
        }

        fn fingerprint(&self) -> String {
            if let Some(ref rt) = self.runtime {
                return rt.backend().identity_fingerprint().to_owned();
            }
            load_or_create_identity(&self.data_dir)
                .map(|(_, fp)| fp)
                .unwrap_or_else(|_| "-".into())
        }

        fn populate_form(&self) {
            let Some(ref c) = self.controls else {
                return;
            };
            let cfg = self.current_config();
            set_text(c.peer_code, &cfg.formatted_peer_code());
            set_text(c.lan_addr, &self.primary_lan_addr());
            set_text(c.fingerprint, &self.fingerprint());
            set_text(c.edit_name, &cfg.device_name);
            set_text(c.edit_port, &cfg.listen_port.to_string());
            set_text(c.edit_pin, &cfg.security_pin);
            set_checked(c.chk_discovery, cfg.lan_discovery);
            set_checked(c.chk_lan_only, cfg.lan_only_mode);
            set_checked(c.chk_audio, cfg.enable_audio);
            set_checked(c.chk_auto_vdd, cfg.auto_virtual_display_on_headless);
            set_checked(c.chk_relay, cfg.relay_enabled);
            set_text(c.edit_relay_url, &cfg.relay_ws_url);
            set_text(c.edit_relay_key, &cfg.relay_access_key);
            set_text(c.edit_relay_pubkey, &cfg.relay_pubkey_hex);
            self.refresh_live_status();
        }

        fn refresh_live_status(&self) {
            let svc = service::query_service_status();
            let cfg = self.current_config();

            let status_line = if let Some(ref rt) = self.runtime {
                let active = rt.backend().active_controller_count();
                let relay_st = rt.relay_state();
                let relay_text = if cfg.lan_only_mode {
                    "仅限局域网".to_owned()
                } else if !cfg.has_valid_relay_config() {
                    "自建中继: 未启用".to_owned()
                } else if relay_st.signal_online {
                    match relay_st.rtt_ms {
                        Some(ms) => format!("自建中继: 在线 ({ms}ms)"),
                        None => "自建中继: 在线".to_owned(),
                    }
                } else if let Some(err) = relay_st.last_error {
                    format!("自建中继: 异常 ({err})")
                } else {
                    "自建中继: 连接中...".to_owned()
                };
                format!(
                    "运行中 (端口 {}) · 活跃控制端: {} · {}",
                    rt.bound_port(),
                    active,
                    relay_text
                )
            } else {
                format!("系统服务托管模式 (端口 {}) · 正在后台守护", cfg.listen_port)
            };

            if let Some(ref c) = self.controls {
                set_text(c.live_status, &status_line);
                set_text(c.lan_addr, &self.primary_lan_addr());
                set_text(c.svc_status_label, &format!("系统服务状态: {}", svc.state_text));
            }

            let tip = format!(
                "DeskHub Agent | ID: {} | 端口 {}",
                cfg.formatted_peer_code(),
                self.runtime
                    .as_ref()
                    .map(|r| r.bound_port())
                    .unwrap_or(cfg.listen_port)
            );
            update_tray_tooltip(self.hwnd, self.tray_icon, &tip);
        }

        fn save_form_and_apply(&mut self) {
            let Some(ref c) = self.controls else {
                return;
            };
            let mut cfg = self.current_config();
            let name = get_text(c.edit_name).trim().to_owned();
            if name.is_empty() {
                show_msg(self.hwnd, "设备名称不能为空。", "DeskHub Agent", true);
                return;
            }
            let port_str = get_text(c.edit_port);
            let Ok(port) = port_str.trim().parse::<u16>() else {
                show_msg(self.hwnd, "监听端口必须是 1024-65535 之间的数字。", "DeskHub Agent", true);
                return;
            };
            if port < 1024 {
                show_msg(self.hwnd, "监听端口建议使用 1024-65535（默认 17582）。", "DeskHub Agent", true);
                return;
            }
            let pin = get_text(c.edit_pin).trim().to_owned();
            if pin.len() < 4 {
                show_msg(self.hwnd, "连接密码长度至少需要 4 位字符。", "DeskHub Agent", true);
                return;
            }
            let relay_enabled = is_checked(c.chk_relay);
            let relay_url = get_text(c.edit_relay_url).trim().to_owned();
            let relay_key = get_text(c.edit_relay_key).trim().to_owned();
            let relay_pubkey = get_text(c.edit_relay_pubkey).trim().to_owned();

            if relay_enabled {
                if relay_url.is_empty()
                    || (!relay_url.starts_with("ws://") && !relay_url.starts_with("wss://"))
                {
                    show_msg(
                        self.hwnd,
                        "启用自建中继时，地址必须以 ws:// 或 wss:// 开头。",
                        "DeskHub Agent",
                        true,
                    );
                    return;
                }
                if relay_key.len() < kuku_proto::MIN_SELF_HOSTED_ACCESS_KEY_LEN {
                    show_msg(
                        self.hwnd,
                        &format!(
                            "自建中继访问密钥长度至少需要 {} 位字符。",
                            kuku_proto::MIN_SELF_HOSTED_ACCESS_KEY_LEN
                        ),
                        "DeskHub Agent",
                        true,
                    );
                    return;
                }
            }

            cfg.device_name = name;
            cfg.listen_port = port;
            cfg.security_pin = pin;
            cfg.lan_discovery = is_checked(c.chk_discovery);
            cfg.lan_only_mode = is_checked(c.chk_lan_only);
            cfg.enable_audio = is_checked(c.chk_audio);
            cfg.auto_virtual_display_on_headless = is_checked(c.chk_auto_vdd);
            cfg.relay_enabled = relay_enabled;
            cfg.relay_ws_url = relay_url;
            cfg.relay_access_key = relay_key;
            cfg.relay_pubkey_hex = relay_pubkey;

            if let Some(ref rt) = self.runtime {
                match rt.apply_config(cfg) {
                    Ok(port_changed) => {
                        self.refresh_live_status();
                        let msg = if port_changed {
                            "配置已保存。其他选项已实时生效，新的监听端口将在重启后生效。"
                        } else {
                            "配置已保存并立即生效！"
                        };
                        show_msg(self.hwnd, msg, "DeskHub Agent", false);
                    }
                    Err(e) => show_msg(self.hwnd, &format!("保存配置失败: {e}"), "DeskHub Agent", true),
                }
            } else {
                // Service companion mode: write directly to C:\ProgramData\DeskHubAgent and restart service
                if let Err(e) = save_config(&self.data_dir, &cfg) {
                    show_msg(
                        self.hwnd,
                        &format!("保存系统服务配置失败（请确认管理员权限）: {e}"),
                        "DeskHub Agent",
                        true,
                    );
                    return;
                }
                if service::is_running_as_admin() {
                    let _ = service::restart_service();
                    self.refresh_live_status();
                    show_msg(
                        self.hwnd,
                        "配置已写入系统服务并重启生效！",
                        "DeskHub Agent",
                        false,
                    );
                } else {
                    let _ = service::relaunch_elevated_for_arg("--restart-service", &self.data_dir);
                    show_msg(
                        self.hwnd,
                        "配置已保存，已请求管理员权限重启系统服务使其生效。",
                        "DeskHub Agent",
                        false,
                    );
                }
            }
        }

        fn handle_install_service(&mut self) {
            if !service::is_running_as_admin() {
                if let Err(e) = service::relaunch_elevated_for_arg("--install-service", &self.data_dir) {
                    show_msg(self.hwnd, &e, "安装系统服务", true);
                } else {
                    // Release in-process port so newly started service binds cleanly
                    if let Some(rt) = self.runtime.take() {
                        rt.stop();
                    }
                    self.service_companion_mode = true;
                    self.data_dir = PathBuf::from(SYSTEM_DATA_DIR);
                    self.refresh_live_status();
                }
                return;
            }
            if let Some(rt) = self.runtime.take() {
                rt.stop();
            }
            match service::install_and_start_service(&self.data_dir) {
                Ok(msg) => {
                    self.service_companion_mode = true;
                    self.data_dir = PathBuf::from(SYSTEM_DATA_DIR);
                    self.populate_form();
                    show_msg(self.hwnd, &msg, "DeskHub 系统服务", false);
                }
                Err(e) => show_msg(self.hwnd, &e, "安装系统服务失败", true),
            }
        }

        fn handle_uninstall_service(&mut self) {
            if !service::is_running_as_admin() {
                if let Err(e) = service::relaunch_elevated_for_arg("--uninstall-service", &self.data_dir) {
                    show_msg(self.hwnd, &e, "卸载系统服务", true);
                }
                return;
            }
            match service::uninstall_service() {
                Ok(msg) => {
                    self.refresh_live_status();
                    show_msg(self.hwnd, &msg, "DeskHub 系统服务", false);
                }
                Err(e) => show_msg(self.hwnd, &e, "卸载系统服务失败", true),
            }
        }
    }

    fn set_text(hwnd: HWND, text: &str) {
        let w = encode_w(text);
        unsafe {
            let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
        }
    }

    fn get_text(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len as usize) + 1];
            let got = GetWindowTextW(hwnd, &mut buf);
            String::from_utf16_lossy(&buf[..got as usize])
        }
    }

    fn set_checked(hwnd: HWND, checked: bool) {
        unsafe {
            let _ = SendMessageW(
                hwnd,
                BM_SETCHECK,
                Some(WPARAM(if checked { BST_CHECKED } else { BST_UNCHECKED })),
                Some(LPARAM(0)),
            );
        }
    }

    fn is_checked(hwnd: HWND) -> bool {
        unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None).0 as usize == BST_CHECKED }
    }

    fn show_msg(hwnd: HWND, text: &str, title: &str, is_err: bool) {
        let t = encode_w(text);
        let cap = encode_w(title);
        let flags = if is_err {
            MB_OK | MB_ICONERROR
        } else {
            MB_OK | MB_ICONINFORMATION
        };
        unsafe {
            let _ = MessageBoxW(Some(hwnd), PCWSTR(t.as_ptr()), PCWSTR(cap.as_ptr()), flags);
        }
    }

    /// Generates a crisp 32×32 ARGB rounded blue-indigo icon with a white monitor glyph in memory.
    fn create_agent_hicon() -> HICON {
        const SIZE: i32 = 32;
        let mut pixels = vec![0u32; (SIZE * SIZE) as usize];
        for y in 0..SIZE {
            for x in 0..SIZE {
                let fx = x as f32 + 0.5 - 16.0;
                let fy = y as f32 + 0.5 - 16.0;
                // Rounded square SDF (radius 7)
                let qx = fx.abs() - 8.5;
                let qy = fy.abs() - 8.5;
                let dist = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - 6.5;
                if dist <= 0.5 {
                    let alpha = ((0.5 - dist).clamp(0.0, 1.0) * 255.0) as u32;
                    // Gradient #2563EB -> #4F46E5
                    let t = (y as f32) / 32.0;
                    let r = (37.0 + (79.0 - 37.0) * t) as u32;
                    let g = (99.0 + (70.0 - 99.0) * t) as u32;
                    let b = (235.0 + (229.0 - 235.0) * t) as u32;

                    // Draw crisp white monitor silhouette inside
                    let in_frame = (7..=24).contains(&x)
                        && (8..=20).contains(&y)
                        && !((9..=22).contains(&x) && (10..=18).contains(&y));
                    let in_dot = (14..=17).contains(&x) && (13..=15).contains(&y);
                    let in_stand = ((14..=17).contains(&x) && (21..=23).contains(&y))
                        || ((11..=20).contains(&x) && y == 24);
                    let color = if in_frame || in_dot || in_stand {
                        (alpha << 24) | 0x00FF_FFFF
                    } else {
                        (alpha << 24) | (r << 16) | (g << 8) | b
                    };
                    pixels[(y * SIZE + x) as usize] = color;
                }
            }
        }

        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: SIZE,
                    biHeight: -SIZE, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let Ok(color_bmp) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            else {
                return HICON::default();
            };
            if !bits.is_null() {
                std::ptr::copy_nonoverlapping(
                    pixels.as_ptr() as *const u8,
                    bits as *mut u8,
                    pixels.len() * 4,
                );
            }
            let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, None);
            let ii = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask_bmp,
                hbmColor: color_bmp,
            };
            let icon = CreateIconIndirect(&ii).unwrap_or_default();
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
            icon
        }
    }

    fn add_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        let tip_w: Vec<u16> = tip.encode_utf16().take(127).collect();
        nid.szTip[..tip_w.len()].copy_from_slice(&tip_w);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn update_tray_tooltip(hwnd: HWND, icon: HICON, tip: &str) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_ICON | NIF_TIP,
            hIcon: icon,
            ..Default::default()
        };
        let tip_w: Vec<u16> = tip.encode_utf16().take(127).collect();
        nid.szTip[..tip_w.len()].copy_from_slice(&tip_w);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn remove_tray_icon(hwnd: HWND) {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn show_tray_menu(hwnd: HWND, state: &AppUiState) {
        let cfg = state.current_config();
        let lan = state.primary_lan_addr();
        let svc = service::query_service_status();
        let active_cnt = state
            .runtime
            .as_ref()
            .map(|r| r.backend().active_controller_count())
            .unwrap_or(0);

        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let append = |id: usize, flags, label: &str| {
                let w = encode_w(label);
                let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
            };

            append(IDM_OPEN, MF_STRING, "打开 DeskHub Agent 设置窗口");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append(IDM_COPY_LAN, MF_STRING, &format!("复制局域网地址 ({lan})"));
            append(
                IDM_COPY_CODE,
                MF_STRING,
                &format!("复制 9 位设备码 ({})", cfg.formatted_peer_code()),
            );
            append(IDM_COPY_PIN, MF_STRING, "复制连接密码");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let kick_flags = if active_cnt > 0 {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            append(
                IDM_KICK_ALL,
                kick_flags,
                &format!("断开所有控制端 (当前 {active_cnt} 个)"),
            );
            let svc_label = if svc.installed {
                "卸载 Windows 系统服务 (管理员)"
            } else {
                "一键安装 Windows 系统服务 (支持锁屏/UAC)"
            };
            append(IDM_SVC_TOGGLE, MF_STRING, svc_label);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append(IDM_EXIT, MF_STRING, "退出 DeskHub Agent");

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                Some(0),
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
        }
    }

    fn make_font(dpi: u32, pt: i32, bold: bool) -> HFONT {
        let height = -((pt * dpi as i32) / 72);
        let face = encode_w("Segoe UI");
        let mut face_arr = [0u16; 32];
        let copy_len = face.len().min(32);
        face_arr[..copy_len].copy_from_slice(&face[..copy_len]);
        unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                PCWSTR(face_arr.as_ptr()),
            )
        }
    }

    fn build_controls(hwnd: HWND, hinst: HINSTANCE, dpi: u32, font: HFONT, bold: HFONT) -> UiControls {
        let s = |v: i32| (v * dpi as i32) / 96;
        let apply_font = |ctrl: HWND, f: HFONT| unsafe {
            let _ = SendMessageW(ctrl, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
        };

        let make_ctrl = |class: &str,
                         text: &str,
                         style: WINDOW_STYLE,
                         ex: WINDOW_EX_STYLE,
                         x: i32,
                         y: i32,
                         w: i32,
                         h: i32,
                         id: i32,
                         use_bold: bool|
         -> HWND {
            let cls_w = encode_w(class);
            let txt_w = encode_w(text);
            let ctrl = unsafe {
                CreateWindowExW(
                    ex,
                    PCWSTR(cls_w.as_ptr()),
                    PCWSTR(txt_w.as_ptr()),
                    style,
                    s(x),
                    s(y),
                    s(w),
                    s(h),
                    Some(hwnd),
                    Some(windows::Win32::UI::WindowsAndMessaging::HMENU(id as isize as *mut c_void)),
                    Some(hinst),
                    None,
                )
                .unwrap_or_default()
            };
            apply_font(ctrl, if use_bold { bold } else { font });
            ctrl
        };

        let static_style = WS_CHILD | WS_VISIBLE;
        let group_style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_GROUPBOX as u32);
        let edit_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let ro_edit_style = edit_style | WINDOW_STYLE(ES_READONLY as u32);
        let btn_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32);
        let chk_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);

        // --- Group 1: 本机连接信息 ---
        make_ctrl("BUTTON", "本机连接信息 (DeskHub 主控端直连 / 扫码填入)", group_style, WINDOW_EX_STYLE(0), 14, 10, 502, 134, 0, true);
        make_ctrl("STATIC", "9 位设备码:", static_style, WINDOW_EX_STYLE(0), 28, 36, 86, 20, 0, false);
        let peer_code = make_ctrl("EDIT", "", ro_edit_style, WS_EX_CLIENTEDGE, 118, 33, 290, 24, IDC_PEER_CODE, true);
        make_ctrl("BUTTON", "复制", btn_style, WINDOW_EX_STYLE(0), 418, 32, 84, 26, IDC_BTN_COPY_CODE, false);

        make_ctrl("STATIC", "局域网地址:", static_style, WINDOW_EX_STYLE(0), 28, 66, 86, 20, 0, false);
        let lan_addr = make_ctrl("EDIT", "", ro_edit_style, WS_EX_CLIENTEDGE, 118, 63, 290, 24, IDC_LAN_ADDR, false);
        make_ctrl("BUTTON", "复制", btn_style, WINDOW_EX_STYLE(0), 418, 62, 84, 26, IDC_BTN_COPY_LAN, false);

        make_ctrl("STATIC", "安全指纹:", static_style, WINDOW_EX_STYLE(0), 28, 95, 86, 20, 0, false);
        let fingerprint = make_ctrl("EDIT", "", ro_edit_style, WS_EX_CLIENTEDGE, 118, 92, 384, 22, IDC_FINGERPRINT, false);

        let live_status = make_ctrl("STATIC", "正在启动...", static_style, WINDOW_EX_STYLE(0), 28, 120, 474, 18, IDC_LIVE_STATUS, true);

        // --- Group 2: 访问与安全设置 ---
        make_ctrl("BUTTON", "访问与安全设置", group_style, WINDOW_EX_STYLE(0), 14, 152, 502, 168, 0, true);
        make_ctrl("STATIC", "设备名称:", static_style, WINDOW_EX_STYLE(0), 28, 178, 72, 20, 0, false);
        let edit_name = make_ctrl("EDIT", "", edit_style, WS_EX_CLIENTEDGE, 104, 175, 226, 24, IDC_EDIT_NAME, false);
        make_ctrl("STATIC", "端口:", static_style, WINDOW_EX_STYLE(0), 342, 178, 40, 20, 0, false);
        let edit_port = make_ctrl(
            "EDIT",
            "",
            edit_style | WINDOW_STYLE(ES_NUMBER as u32),
            WS_EX_CLIENTEDGE,
            384,
            175,
            118,
            24,
            IDC_EDIT_PORT,
            false,
        );

        make_ctrl("STATIC", "连接密码:", static_style, WINDOW_EX_STYLE(0), 28, 210, 72, 20, 0, false);
        let edit_pin = make_ctrl("EDIT", "", edit_style, WS_EX_CLIENTEDGE, 104, 207, 226, 24, IDC_EDIT_PIN, true);
        make_ctrl("BUTTON", "随机重置", btn_style, WINDOW_EX_STYLE(0), 338, 206, 80, 26, IDC_BTN_REGEN_PIN, false);
        make_ctrl("BUTTON", "复制", btn_style, WINDOW_EX_STYLE(0), 424, 206, 78, 26, IDC_BTN_COPY_PIN, false);

        let chk_discovery = make_ctrl("BUTTON", "启用局域网自动发现 (UDP 17583)", chk_style, WINDOW_EX_STYLE(0), 28, 244, 232, 22, IDC_CHK_DISCOVERY, false);
        let chk_lan_only = make_ctrl("BUTTON", "仅限局域网直连 (禁用中继)", chk_style, WINDOW_EX_STYLE(0), 270, 244, 230, 22, IDC_CHK_LAN_ONLY, false);
        let chk_audio = make_ctrl("BUTTON", "回传系统音频 (WASAPI 环回)", chk_style, WINDOW_EX_STYLE(0), 28, 272, 232, 22, IDC_CHK_AUDIO, false);
        let chk_auto_vdd = make_ctrl("BUTTON", "无显示器时自动挂载虚拟屏", chk_style, WINDOW_EX_STYLE(0), 270, 272, 230, 22, IDC_CHK_AUTO_VDD, false);

        // --- Group 3: 自建中继服务器 ---
        make_ctrl("BUTTON", "自建中继服务器 (deskhub-relay · 跨网/公网端到端加密)", group_style, WINDOW_EX_STYLE(0), 14, 328, 502, 134, 0, true);
        let chk_relay = make_ctrl("BUTTON", "启用自建中继在线待命 (不经过任何第三方官方通道)", chk_style, WINDOW_EX_STYLE(0), 28, 352, 460, 22, IDC_CHK_RELAY, false);

        make_ctrl("STATIC", "中继地址:", static_style, WINDOW_EX_STYLE(0), 28, 382, 72, 20, 0, false);
        let edit_relay_url = make_ctrl("EDIT", "", edit_style, WS_EX_CLIENTEDGE, 104, 379, 398, 24, IDC_EDIT_RELAY_URL, false);

        make_ctrl("STATIC", "访问密钥:", static_style, WINDOW_EX_STYLE(0), 28, 412, 72, 20, 0, false);
        let edit_relay_key = make_ctrl("EDIT", "", edit_style, WS_EX_CLIENTEDGE, 104, 409, 190, 24, IDC_EDIT_RELAY_KEY, false);
        make_ctrl("STATIC", "节点公钥:", static_style, WINDOW_EX_STYLE(0), 302, 412, 66, 20, 0, false);
        let edit_relay_pubkey = make_ctrl("EDIT", "", edit_style, WS_EX_CLIENTEDGE, 370, 409, 132, 24, IDC_EDIT_RELAY_PUBKEY, false);

        // --- Group 4: Windows 系统服务 ---
        make_ctrl("BUTTON", "Windows 系统服务 (开机自启 · 锁屏 Winlogon · UAC 提权穿透 · Ctrl+Alt+Del)", group_style, WINDOW_EX_STYLE(0), 14, 470, 502, 70, 0, true);
        let svc_status_label = make_ctrl("STATIC", "系统服务状态: 查询中...", static_style, WINDOW_EX_STYLE(0), 28, 498, 250, 22, IDC_SVC_STATUS_LABEL, false);
        make_ctrl("BUTTON", "安装并启动服务", btn_style, WINDOW_EX_STYLE(0), 284, 494, 114, 28, IDC_BTN_SVC_INSTALL, false);
        make_ctrl("BUTTON", "卸载服务", btn_style, WINDOW_EX_STYLE(0), 406, 494, 96, 28, IDC_BTN_SVC_UNINSTALL, false);

        // --- Bottom Bar ---
        make_ctrl("BUTTON", "断开所有控制端", btn_style, WINDOW_EX_STYLE(0), 14, 550, 128, 30, IDC_BTN_KICK_ALL, false);
        make_ctrl("BUTTON", "保存并生效", btn_style, WINDOW_EX_STYLE(0), 286, 550, 118, 30, IDC_BTN_SAVE, true);
        make_ctrl("BUTTON", "隐藏到托盘", btn_style, WINDOW_EX_STYLE(0), 412, 550, 104, 30, IDC_BTN_HIDE, false);

        UiControls {
            peer_code,
            lan_addr,
            fingerprint,
            live_status,
            edit_name,
            edit_port,
            edit_pin,
            chk_discovery,
            chk_lan_only,
            chk_audio,
            chk_auto_vdd,
            chk_relay,
            edit_relay_url,
            edit_relay_key,
            edit_relay_pubkey,
            svc_status_label,
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut RefCell<AppUiState>;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        let state_cell = unsafe { &*ptr };

        match msg {
            WM_TRAY_CALLBACK => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                match ev {
                    WM_LBUTTONDBLCLK | WM_LBUTTONUP => unsafe {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    },
                    WM_RBUTTONUP => {
                        let st = state_cell.borrow();
                        show_tray_menu(hwnd, &st);
                    }
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_TIMER => {
                if wparam.0 == TIMER_REFRESH_ID {
                    state_cell.borrow().refresh_live_status();
                }
                return LRESULT(0);
            }
            WM_COMMAND => {
                let cmd_id = (wparam.0 & 0xFFFF) as i32;
                let cmd_usize = cmd_id as usize;
                match cmd_id {
                    IDC_BTN_COPY_CODE => {
                        let code = state_cell.borrow().current_config().formatted_peer_code();
                        let _ = clipboard::write_clipboard_text(&code);
                    }
                    IDC_BTN_COPY_LAN => {
                        let addr = state_cell.borrow().primary_lan_addr();
                        let _ = clipboard::write_clipboard_text(&addr);
                    }
                    IDC_BTN_COPY_PIN => {
                        let pin = state_cell.borrow().current_config().security_pin;
                        let _ = clipboard::write_clipboard_text(&pin);
                    }
                    IDC_BTN_REGEN_PIN => {
                        let new_pin = generate_random_pin(8);
                        if let Some(ref c) = state_cell.borrow().controls {
                            set_text(c.edit_pin, &new_pin);
                        }
                    }
                    IDC_BTN_KICK_ALL => {
                        if let Some(ref rt) = state_cell.borrow().runtime {
                            rt.backend().kick_all_controllers();
                            state_cell.borrow().refresh_live_status();
                        }
                    }
                    id if id == IDC_BTN_SAVE || id == IDOK.0 => {
                        state_cell.borrow_mut().save_form_and_apply();
                    }
                    IDC_BTN_HIDE => unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    },
                    IDC_BTN_SVC_INSTALL => {
                        state_cell.borrow_mut().handle_install_service();
                    }
                    IDC_BTN_SVC_UNINSTALL => {
                        state_cell.borrow_mut().handle_uninstall_service();
                    }
                    _ => match cmd_usize {
                        IDM_OPEN => unsafe {
                            let _ = ShowWindow(hwnd, SW_SHOW);
                            let _ = ShowWindow(hwnd, SW_RESTORE);
                            let _ = SetForegroundWindow(hwnd);
                        },
                        IDM_COPY_LAN => {
                            let addr = state_cell.borrow().primary_lan_addr();
                            let _ = clipboard::write_clipboard_text(&addr);
                        }
                        IDM_COPY_CODE => {
                            let code = state_cell.borrow().current_config().formatted_peer_code();
                            let _ = clipboard::write_clipboard_text(&code);
                        }
                        IDM_COPY_PIN => {
                            let pin = state_cell.borrow().current_config().security_pin;
                            let _ = clipboard::write_clipboard_text(&pin);
                        }
                        IDM_KICK_ALL => {
                            if let Some(ref rt) = state_cell.borrow().runtime {
                                rt.backend().kick_all_controllers();
                            }
                        }
                        IDM_SVC_TOGGLE => {
                            let installed = service::query_service_status().installed;
                            if installed {
                                state_cell.borrow_mut().handle_uninstall_service();
                            } else {
                                state_cell.borrow_mut().handle_install_service();
                            }
                        }
                        IDM_EXIT => unsafe {
                            let _ = DestroyWindow(hwnd);
                        },
                        _ => {}
                    },
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                // Closing window minimizes cleanly to system tray rather than killing the agent.
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_REFRESH_ID);
                }
                remove_tray_icon(hwnd);
                {
                    let mut st = state_cell.borrow_mut();
                    if let Some(rt) = st.runtime.take() {
                        rt.stop();
                    }
                    unsafe {
                        let _ = DestroyIcon(st.tray_icon);
                        let _ = DeleteObject(HGDIOBJ(st.font_regular.0));
                        let _ = DeleteObject(HGDIOBJ(st.font_bold.0));
                    }
                }
                unsafe { PostQuitMessage(0) };
                return LRESULT(0);
            }
            _ => {}
        }

        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub fn run(initial_data_dir: PathBuf, start_hidden: bool) -> Result<(), String> {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }

        let svc_running = service::query_service_status().running;
        let (effective_dir, tokio_rt, runtime) = if svc_running {
            // Service already owns port 17582 — launch tray in Service Companion Mode.
            (PathBuf::from(SYSTEM_DATA_DIR), None, None)
        } else {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(4)
                .build()
                .map_err(|e| format!("初始化 Tokio 异步运行时失败: {e}"))?;
            let agent = AgentRuntime::start_on(
                rt.handle().clone(),
                initial_data_dir.clone(),
                "0.0.0.0",
                None,
                true,
            )?;
            (initial_data_dir, Some(rt), Some(Arc::new(agent)))
        };

        let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .map_err(|e| format!("GetModuleHandleW failed: {e}"))?
            .into();
        let tray_icon = create_agent_hicon();
        let bg_brush = unsafe { GetSysColorBrush(COLOR_BTNFACE) };

        let class_name = encode_w("DeskHubAgentTrayWndClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hIcon: tray_icon,
            hIconSm: tray_icon,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            hbrBackground: bg_brush,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            RegisterClassExW(&wc);
        }

        let title = encode_w(&format!(
            "DeskHub Agent v{AGENT_VERSION} — 轻量化 Windows 被控端"
        ));
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                100,
                100,
                548,
                630,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("创建原生设置窗口失败: {e}"))?
        };

        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let win_w = (548 * dpi as i32) / 96;
        let win_h = (630 * dpi as i32) / 96;
        let scr_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let scr_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        let pos_x = ((scr_w - win_w) / 2).max(20);
        let pos_y = ((scr_h - win_h) / 2).max(20);
        unsafe {
            let _ = SetWindowPos(hwnd, None, pos_x, pos_y, win_w, win_h, SWP_NOZORDER);
        }

        let font_regular = make_font(dpi, 9, false);
        let font_bold = make_font(dpi, 9, true);
        let controls = build_controls(hwnd, hinst, dpi, font_regular, font_bold);

        let state = Box::new(RefCell::new(AppUiState {
            hwnd,
            tray_icon,
            font_regular,
            font_bold,
            data_dir: effective_dir,
            service_companion_mode: svc_running,
            _tokio_rt: tokio_rt,
            runtime,
            controls: Some(controls),
        }));
        let state_ptr = Box::into_raw(state);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
        }

        unsafe {
            (*state_ptr).borrow().populate_form();
        }
        add_tray_icon(hwnd, tray_icon, "DeskHub Agent");
        unsafe {
            (*state_ptr).borrow().refresh_live_status();
            let _ = SetTimer(Some(hwnd), TIMER_REFRESH_ID, 1_500, None);
            if !start_hidden {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
        }

        let mut msg = MSG::default();
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // Drop boxed AppUiState after WM_DESTROY completes
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(state_ptr));
        }
        Ok(())
    }
}
