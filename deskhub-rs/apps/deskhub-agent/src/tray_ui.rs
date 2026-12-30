//! Modern Native Win32 System Tray (`Shell_NotifyIconW`) + Minimalist High-DPI Card Window.
//!
//! Architecture & Stability Guarantees:
//! - Zero WebView2, zero Electron, zero Tauri: starts instantaneously, uses < 10 MB RAM.
//! - Zero `RefCell` in `wnd_proc`: all shared UI/runtime state lives behind `parking_lot::Mutex`
//!   and EVERY lock is strictly dropped BEFORE invoking any Win32 API that can pump nested
//!   messages (`TrackPopupMenu`, `MessageBoxW`, `ShowWindow`, `DestroyWindow`, `ShellExecuteW`),
//!   eliminating reentrancy panics/aborts (`0xc0000409`) by construction.
//! - Uses embedded high-DPI `icons/agent.ico` (Resource ID 1), ComCtl32 v6 visual styles,
//!   Windows 11 DWM white caption styling, double-buffered rounded cards, flat modern inputs,
//!   and inline toast notifications.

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
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DwmSetWindowAttribute,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, CreateBitmap, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH,
        DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
        DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FF_SWISS, FW_BOLD, FW_NORMAL,
        FW_SEMIBOLD, FillRect, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect, LineTo, MoveToEx,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkColor,
        SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
        Shell_NotifyIconW, ShellExecuteW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_OWNERDRAW, CreateIconIndirect,
        CreatePopupMenu, CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, DispatchMessageW, DrawIconEx, EN_KILLFOCUS, EN_SETFOCUS, ES_AUTOHSCROLL,
        ES_NUMBER, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW, GetSystemMetrics,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HICON, HMENU,
        ICONINFO, IDC_ARROW, IDOK, IMAGE_ICON, KillTimer, LR_DEFAULTCOLOR, LoadCursorW, LoadImageW,
        MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
        RegisterWindowMessageW, SC_MINIMIZE, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE,
        SW_SHOW, SW_SHOWNORMAL, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetTimer,
        SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC,
        WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_PAINT,
        WM_RBUTTONUP, WM_SETFONT, WM_SYSCOMMAND, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD,
        WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    };
    use windows::core::PCWSTR;

    use crate::backend::AgentRuntime;
    use crate::clipboard;
    use crate::config::{
        AGENT_VERSION, AgentConfig, SYSTEM_DATA_DIR, config_file_path, generate_random_pin,
        load_or_create_identity, load_or_init_config, save_config,
    };
    use crate::service;

    // Logical client dimensions (96 DPI baseline)
    const CLIENT_W: i32 = 468;
    const CLIENT_H: i32 = 548;

    const WM_TRAY_CALLBACK: u32 = WM_APP + 10;
    const WM_SHOW_EXISTING: u32 = WM_APP + 11;
    const TRAY_UID: u32 = 1001;
    const TIMER_REFRESH_ID: usize = 2001;

    // Control IDs
    const IDC_BTN_COPY_CODE: i32 = 102;
    const IDC_BTN_COPY_LAN: i32 = 104;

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

    const IDC_BTN_SVC_TOGGLE: i32 = 131;
    const IDC_BTN_OPEN_CFG: i32 = 132;

    const IDC_BTN_RELOAD: i32 = 139;
    const IDC_BTN_KICK_ALL: i32 = 140;
    const IDC_BTN_SAVE: i32 = 141;
    const IDC_BTN_HIDE: i32 = 142;

    // Tray Menu IDs
    const IDM_OPEN: usize = 3001;
    const IDM_COPY_LAN: usize = 3002;
    const IDM_COPY_CODE: usize = 3003;
    const IDM_COPY_PIN: usize = 3004;
    const IDM_OPEN_CFG: usize = 3005;
    const IDM_RELOAD_CFG: usize = 3006;
    const IDM_KICK_ALL: usize = 3007;
    const IDM_SVC_TOGGLE: usize = 3008;
    const IDM_EXIT: usize = 3009;

    const BST_CHECKED: usize = 1;
    const BST_UNCHECKED: usize = 0;

    // Color palette (Windows COLORREF is 0x00BBGGRR)
    const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
    }

    const COL_BG: COLORREF = rgb(244, 246, 250); // #F4F6FA
    const COL_WHITE: COLORREF = rgb(255, 255, 255); // #FFFFFF
    const COL_CARD_BORDER: COLORREF = rgb(226, 232, 240); // #E2E8F0
    const COL_INPUT_BORDER: COLORREF = rgb(203, 213, 225); // #CBD5E1
    const COL_DIVIDER: COLORREF = rgb(241, 245, 249); // #F1F5F9
    const COL_TEXT_PRIMARY: COLORREF = rgb(15, 23, 42); // #0F172A
    const COL_TEXT_BODY: COLORREF = rgb(51, 65, 85); // #334155
    const COL_TEXT_MUTED: COLORREF = rgb(100, 116, 139); // #64748B
    const COL_TEXT_SUBTLE: COLORREF = rgb(148, 163, 184); // #94A3B8
    const COL_BLUE: COLORREF = rgb(37, 99, 235); // #2563EB
    const COL_BLUE_PRESSED: COLORREF = rgb(29, 78, 216); // #1D4ED8
    const COL_BLUE_SOFT: COLORREF = rgb(239, 246, 255); // #EFF6FF
    const COL_BLUE_BORDER: COLORREF = rgb(191, 219, 254); // #BFDBFE
    const COL_GREEN: COLORREF = rgb(5, 150, 105); // #059669
    const COL_GREEN_SOFT: COLORREF = rgb(236, 253, 245); // #ECFDF5
    const COL_GREEN_BORDER: COLORREF = rgb(167, 243, 208); // #A7F3D0
    const COL_AMBER: COLORREF = rgb(180, 83, 9); // #B45309
    const COL_AMBER_SOFT: COLORREF = rgb(255, 251, 235); // #FFFBEB
    const COL_AMBER_BORDER: COLORREF = rgb(253, 230, 138); // #FDE68A
    const COL_RED: COLORREF = rgb(220, 38, 38); // #DC2626
    const COL_BTN_SEC_PRESSED: COLORREF = rgb(241, 245, 249); // #F1F5F9

    fn encode_w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum StatusTone {
        Running,
        Service,
        Warning,
    }

    #[derive(Clone)]
    struct UiSnapshot {
        peer_code: String,
        lan_addr: String,
        fingerprint: String,
        active_controllers: usize,
        header_pill: String,
        header_tone: StatusTone,
        relay_status_text: String,
        relay_online: bool,
        relay_warn: bool,
        svc_installed: bool,
        svc_running: bool,
        svc_state_text: String,
        toast: Option<(String, bool)>,
        focused_edit_id: i32,
    }

    struct UiControls {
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
        btn_svc_toggle: HWND,
    }

    struct UiResources {
        icon_large: HICON,
        icon_small: HICON,
        font_title: HFONT,
        font_peer: HFONT,
        font_bold: HFONT,
        font_regular: HFONT,
        font_small: HFONT,
        brush_white: HBRUSH,
        brush_bg: HBRUSH,
    }

    struct RuntimeSlot {
        data_dir: PathBuf,
        _service_companion_mode: bool,
        _tokio_rt: Option<tokio::runtime::Runtime>,
        runtime: Option<Arc<AgentRuntime>>,
        toast: Option<(String, bool, Instant)>,
        focused_edit_id: i32,
        last_svc_installed: bool,
    }

    struct AppController {
        hwnd: HWND,
        dpi: u32,
        taskbar_created_msg: u32,
        res: UiResources,
        controls: UiControls,
        slot: Mutex<RuntimeSlot>,
    }

    impl AppController {
        fn scale(&self, v: i32) -> i32 {
            (v * self.dpi as i32) / 96
        }

        fn current_config(&self) -> AgentConfig {
            let (rt, dir) = {
                let g = self.slot.lock();
                (g.runtime.clone(), g.data_dir.clone())
            };
            if let Some(rt) = rt {
                return rt.config_snapshot();
            }
            load_or_init_config(&dir).unwrap_or_else(|_| AgentConfig::generate_default())
        }

        fn primary_lan_addr(&self) -> String {
            let (rt, dir) = {
                let g = self.slot.lock();
                (g.runtime.clone(), g.data_dir.clone())
            };
            if let Some(rt) = rt {
                return rt
                    .local_lan_endpoints()
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| format!("127.0.0.1:{}", rt.bound_port()));
            }
            let cfg = load_or_init_config(&dir).unwrap_or_else(|_| AgentConfig::generate_default());
            kuku_remote::detect_local_lan_ips(cfg.listen_port)
                .into_iter()
                .next()
                .unwrap_or_else(|| format!("127.0.0.1:{}", cfg.listen_port))
        }

        fn data_dir(&self) -> PathBuf {
            self.slot.lock().data_dir.clone()
        }

        fn set_toast(&self, text: impl Into<String>, is_err: bool) {
            {
                let mut g = self.slot.lock();
                g.toast = Some((text.into(), is_err, Instant::now() + Duration::from_secs(4)));
            }
            self.request_repaint();
        }

        fn set_focused_edit(&self, id: i32) {
            {
                let mut g = self.slot.lock();
                if g.focused_edit_id == id {
                    return;
                }
                g.focused_edit_id = id;
            }
            self.request_repaint();
        }

        fn request_repaint(&self) {
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd), None, false);
            }
        }

        fn build_snapshot(&self) -> UiSnapshot {
            let (rt, dir, toast, focused_edit_id) = {
                let mut g = self.slot.lock();
                let active_toast = match &g.toast {
                    Some((msg, is_err, exp)) if Instant::now() < *exp => {
                        Some((msg.clone(), *is_err))
                    }
                    _ => {
                        g.toast = None;
                        None
                    }
                };
                (
                    g.runtime.clone(),
                    g.data_dir.clone(),
                    active_toast,
                    g.focused_edit_id,
                )
            };

            let svc = service::query_service_status();
            let cfg = if let Some(ref r) = rt {
                r.config_snapshot()
            } else {
                load_or_init_config(&dir).unwrap_or_else(|_| AgentConfig::generate_default())
            };
            let lan_addr = if let Some(ref r) = rt {
                r.local_lan_endpoints()
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| format!("127.0.0.1:{}", r.bound_port()))
            } else {
                kuku_remote::detect_local_lan_ips(cfg.listen_port)
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| format!("127.0.0.1:{}", cfg.listen_port))
            };
            let fingerprint = if let Some(ref r) = rt {
                r.backend().identity_fingerprint().to_owned()
            } else {
                load_or_create_identity(&dir)
                    .map(|(_, fp)| fp)
                    .unwrap_or_else(|_| "-".into())
            };

            let (active_controllers, header_pill, header_tone, relay_status_text, relay_online, relay_warn) =
                if let Some(ref r) = rt {
                    let active = r.backend().active_controller_count();
                    let relay_st = r.relay_state();
                    let (r_txt, r_ok, r_warn) = if cfg.lan_only_mode {
                        ("仅限局域网".to_owned(), false, false)
                    } else if !cfg.has_valid_relay_config() {
                        ("未启用".to_owned(), false, false)
                    } else if relay_st.signal_online {
                        let txt = match relay_st.rtt_ms {
                            Some(ms) => format!("中继在线 · {ms}ms"),
                            None => "中继在线".to_owned(),
                        };
                        (txt, true, false)
                    } else if let Some(err) = relay_st.last_error {
                        (format!("中继异常: {err}"), false, true)
                    } else {
                        ("中继连接中...".to_owned(), false, false)
                    };
                    let pill = format!("运行中 · 端口 {}", r.bound_port());
                    let tone = if r_warn {
                        StatusTone::Warning
                    } else {
                        StatusTone::Running
                    };
                    (active, pill, tone, r_txt, r_ok, r_warn)
                } else {
                    (
                        0,
                        format!("系统服务托管 · {}", cfg.listen_port),
                        StatusTone::Service,
                        if cfg.has_valid_relay_config() {
                            "由系统服务托管".to_owned()
                        } else {
                            "未启用".to_owned()
                        },
                        false,
                        false,
                    )
                };

            UiSnapshot {
                peer_code: cfg.formatted_peer_code(),
                lan_addr,
                fingerprint,
                active_controllers,
                header_pill,
                header_tone,
                relay_status_text,
                relay_online,
                relay_warn,
                svc_installed: svc.installed,
                svc_running: svc.running,
                svc_state_text: svc.state_text,
                toast,
                focused_edit_id,
            }
        }

        fn populate_form(&self) {
            let cfg = self.current_config();
            set_text(self.controls.edit_name, &cfg.device_name);
            set_text(self.controls.edit_port, &cfg.listen_port.to_string());
            set_text(self.controls.edit_pin, &cfg.security_pin);
            set_checked(self.controls.chk_discovery, cfg.lan_discovery);
            set_checked(self.controls.chk_lan_only, cfg.lan_only_mode);
            set_checked(self.controls.chk_audio, cfg.enable_audio);
            set_checked(self.controls.chk_auto_vdd, cfg.auto_virtual_display_on_headless);
            set_checked(self.controls.chk_relay, cfg.relay_enabled);
            set_text(self.controls.edit_relay_url, &cfg.relay_ws_url);
            set_text(self.controls.edit_relay_key, &cfg.relay_access_key);
            set_text(self.controls.edit_relay_pubkey, &cfg.relay_pubkey_hex);
            self.refresh_live_status();
        }

        fn refresh_live_status(&self) {
            let snap = self.build_snapshot();
            let svc_btn_changed = {
                let mut g = self.slot.lock();
                let changed = g.last_svc_installed != snap.svc_installed;
                g.last_svc_installed = snap.svc_installed;
                changed
            };
            if svc_btn_changed {
                set_text(
                    self.controls.btn_svc_toggle,
                    if snap.svc_installed { "卸载服务" } else { "安装服务" },
                );
            }
            let tip = format!("DeskHub Agent | ID: {} | {}", snap.peer_code, snap.header_pill);
            update_tray_tooltip(self.hwnd, self.res.icon_small, &tip);
            self.request_repaint();
        }

        fn save_form_and_apply(&self) {
            let mut cfg = self.current_config();
            let name = get_text(self.controls.edit_name).trim().to_owned();
            if name.is_empty() {
                self.set_toast("设备名称不能为空", true);
                return;
            }
            let port_str = get_text(self.controls.edit_port);
            let Ok(port) = port_str.trim().parse::<u16>() else {
                self.set_toast("监听端口必须是 1024-65535 的数字", true);
                return;
            };
            if port < 1024 {
                self.set_toast("监听端口需在 1024-65535 之间（默认 17582）", true);
                return;
            }
            let pin = get_text(self.controls.edit_pin).trim().to_owned();
            if pin.len() < 4 {
                self.set_toast("连接密码至少需要 4 位字符", true);
                return;
            }
            let relay_enabled = is_checked(self.controls.chk_relay);
            let relay_url = get_text(self.controls.edit_relay_url).trim().to_owned();
            let relay_key = get_text(self.controls.edit_relay_key).trim().to_owned();
            let relay_pubkey = get_text(self.controls.edit_relay_pubkey).trim().to_owned();

            if relay_enabled {
                if relay_url.is_empty()
                    || (!relay_url.starts_with("ws://") && !relay_url.starts_with("wss://"))
                {
                    self.set_toast("中继地址必须以 ws:// 或 wss:// 开头", true);
                    return;
                }
                if relay_key.len() < kuku_proto::MIN_SELF_HOSTED_ACCESS_KEY_LEN {
                    self.set_toast(
                        format!(
                            "自建中继访问密钥至少需要 {} 位字符",
                            kuku_proto::MIN_SELF_HOSTED_ACCESS_KEY_LEN
                        ),
                        true,
                    );
                    return;
                }
            }

            cfg.device_name = name;
            cfg.listen_port = port;
            cfg.security_pin = pin;
            cfg.lan_discovery = is_checked(self.controls.chk_discovery);
            cfg.lan_only_mode = is_checked(self.controls.chk_lan_only);
            cfg.enable_audio = is_checked(self.controls.chk_audio);
            cfg.auto_virtual_display_on_headless = is_checked(self.controls.chk_auto_vdd);
            cfg.relay_enabled = relay_enabled;
            cfg.relay_ws_url = relay_url;
            cfg.relay_access_key = relay_key;
            cfg.relay_pubkey_hex = relay_pubkey;

            let (rt, dir) = {
                let g = self.slot.lock();
                (g.runtime.clone(), g.data_dir.clone())
            };

            if let Some(rt) = rt {
                match rt.apply_config(cfg) {
                    Ok(port_changed) => {
                        let msg = if port_changed {
                            "✓ 已保存（新端口重启后生效，其余选项已即时生效）"
                        } else {
                            "✓ 配置已保存并立即生效"
                        };
                        self.set_toast(msg, false);
                        self.refresh_live_status();
                    }
                    Err(e) => self.set_toast(format!("保存配置失败: {e}"), true),
                }
            } else {
                if let Err(e) = save_config(&dir, &cfg) {
                    self.set_toast(format!("写入系统服务配置失败（需管理员权限）: {e}"), true);
                    return;
                }
                if service::is_running_as_admin() {
                    let _ = service::restart_service();
                    self.set_toast("✓ 配置已写入系统服务并重启生效", false);
                    self.refresh_live_status();
                } else {
                    let _ = service::relaunch_elevated_for_arg("--restart-service", &dir);
                    self.set_toast("✓ 已保存，正在请求管理员权限重启服务", false);
                }
            }
        }

        fn reload_from_disk(&self) {
            let (rt, dir) = {
                let g = self.slot.lock();
                (g.runtime.clone(), g.data_dir.clone())
            };
            match load_or_init_config(&dir) {
                Ok(cfg) => {
                    if let Some(rt) = rt {
                        match rt.apply_config(cfg) {
                            Ok(port_changed) => {
                                self.populate_form();
                                let msg = if port_changed {
                                    "✓ 已从磁盘重载配置（新端口重启后生效）"
                                } else {
                                    "✓ 已从磁盘重载配置并生效"
                                };
                                self.set_toast(msg, false);
                            }
                            Err(e) => self.set_toast(format!("重载失败: {e}"), true),
                        }
                    } else {
                        self.populate_form();
                        self.set_toast("✓ 已从配置文件刷新显示", false);
                    }
                }
                Err(e) => self.set_toast(format!("读取配置文件失败: {e}"), true),
            }
        }

        fn open_config_file(&self) {
            let dir = self.data_dir();
            let _ = load_or_init_config(&dir);
            let cfg_path = config_file_path(&dir);
            let verb = encode_w("open");
            let file = encode_w(&cfg_path.to_string_lossy());
            let hinst = unsafe {
                ShellExecuteW(
                    Some(self.hwnd),
                    PCWSTR(verb.as_ptr()),
                    PCWSTR(file.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if (hinst.0 as isize) <= 32 {
                // Fallback to notepad.exe when `.json` has no default file association
                let np = encode_w("notepad.exe");
                let arg = encode_w(&format!("\"{}\"", cfg_path.to_string_lossy()));
                unsafe {
                    let _ = ShellExecuteW(
                        Some(self.hwnd),
                        PCWSTR(verb.as_ptr()),
                        PCWSTR(np.as_ptr()),
                        PCWSTR(arg.as_ptr()),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                }
            }
            self.set_toast("已打开配置文件，修改保存后点击「重载配置」生效", false);
        }

        fn handle_toggle_service(&self) {
            let installed = service::query_service_status().installed;
            if installed {
                self.handle_uninstall_service();
            } else {
                self.handle_install_service();
            }
        }

        fn handle_install_service(&self) {
            let dir = self.data_dir();
            if !service::is_running_as_admin() {
                if let Err(e) = service::relaunch_elevated_for_arg("--install-service", &dir) {
                    self.set_toast(format!("提权安装服务取消或失败: {e}"), true);
                } else {
                    let old_rt = {
                        let mut g = self.slot.lock();
                        g._service_companion_mode = true;
                        g.data_dir = PathBuf::from(SYSTEM_DATA_DIR);
                        g.runtime.take()
                    };
                    if let Some(rt) = old_rt {
                        rt.stop();
                    }
                    self.set_toast("✓ 已发起系统服务安装，稍后自动切换托管状态", false);
                    self.refresh_live_status();
                }
                return;
            }
            let old_rt = self.slot.lock().runtime.take();
            if let Some(rt) = old_rt {
                rt.stop();
            }
            match service::install_and_start_service(&dir) {
                Ok(_) => {
                    {
                        let mut g = self.slot.lock();
                        g._service_companion_mode = true;
                        g.data_dir = PathBuf::from(SYSTEM_DATA_DIR);
                    }
                    self.populate_form();
                    self.set_toast("✓ Windows 系统服务已安装并启动", false);
                }
                Err(e) => self.set_toast(format!("安装服务失败: {e}"), true),
            }
        }

        fn handle_uninstall_service(&self) {
            let dir = self.data_dir();
            if !service::is_running_as_admin() {
                if let Err(e) = service::relaunch_elevated_for_arg("--uninstall-service", &dir) {
                    self.set_toast(format!("提权卸载服务取消或失败: {e}"), true);
                } else {
                    self.set_toast("✓ 已发起卸载系统服务请求", false);
                }
                return;
            }
            match service::uninstall_service() {
                Ok(_) => {
                    self.refresh_live_status();
                    self.set_toast("✓ Windows 系统服务已卸载", false);
                }
                Err(e) => self.set_toast(format!("卸载服务失败: {e}"), true),
            }
        }

        fn kick_all_controllers(&self) {
            let rt = self.slot.lock().runtime.clone();
            if let Some(rt) = rt {
                let before = rt.backend().active_controller_count();
                rt.backend().kick_all_controllers();
                if before > 0 {
                    self.set_toast(format!("✓ 已断开 {before} 个活跃控制端"), false);
                } else {
                    self.set_toast("当前没有活跃的远控连接", false);
                }
                self.refresh_live_status();
            } else {
                self.set_toast("系统服务模式下请使用重启服务断开连接", false);
            }
        }

        fn stop_runtime_for_exit(&self) {
            let old_rt = self.slot.lock().runtime.take();
            if let Some(rt) = old_rt {
                rt.stop();
            }
        }

        fn paint_window(&self) {
            let snap = self.build_snapshot();
            let s = |v: i32| self.scale(v);

            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(self.hwnd, &mut ps);
                if hdc.0.is_null() {
                    return;
                }
                let mut rc = RECT::default();
                let _ = GetClientRect(self.hwnd, &mut rc);
                let w = (rc.right - rc.left).max(1);
                let h = (rc.bottom - rc.top).max(1);

                // Double-buffered offscreen DC to eliminate flicker completely
                let mem_dc = CreateCompatibleDC(Some(hdc));
                let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
                let old_bmp = SelectObject(mem_dc, HGDIOBJ(mem_bmp.0));

                let _ = FillRect(mem_dc, &rc, self.res.brush_bg);
                SetBkMode(mem_dc, TRANSPARENT);

                // 1. White top header banner
                let header_rc = RECT {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: s(64),
                };
                let _ = FillRect(mem_dc, &header_rc, self.res.brush_white);
                draw_hline(mem_dc, 0, s(64), w, COL_CARD_BORDER);

                // Brand icon
                if !self.res.icon_large.0.is_null() {
                    let _ = DrawIconEx(
                        mem_dc,
                        s(18),
                        s(16),
                        self.res.icon_large,
                        s(32),
                        s(32),
                        0,
                        None,
                        DI_NORMAL,
                    );
                }

                // Header title & subtitle
                draw_text(
                    mem_dc,
                    "DeskHub Agent",
                    RECT { left: s(60), top: s(13), right: s(240), bottom: s(35) },
                    self.res.font_title,
                    COL_TEXT_PRIMARY,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_text(
                    mem_dc,
                    &format!("v{AGENT_VERSION} · 轻量化 Windows 被控端"),
                    RECT { left: s(60), top: s(36), right: s(265), bottom: s(52) },
                    self.res.font_small,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                // Status pill on right of header
                let (pill_bg, pill_border, pill_fg) = match snap.header_tone {
                    StatusTone::Running => (COL_GREEN_SOFT, COL_GREEN_BORDER, COL_GREEN),
                    StatusTone::Service => (COL_BLUE_SOFT, COL_BLUE_BORDER, COL_BLUE),
                    StatusTone::Warning => (COL_AMBER_SOFT, COL_AMBER_BORDER, COL_AMBER),
                };
                let pill_rc = RECT {
                    left: s(274),
                    top: s(19),
                    right: s(452),
                    bottom: s(45),
                };
                draw_round_rect(mem_dc, pill_rc, s(13), pill_bg, pill_border, 1);
                draw_dot(mem_dc, s(285), s(28), s(8), pill_fg);
                draw_text(
                    mem_dc,
                    &snap.header_pill,
                    RECT { left: s(298), top: s(19), right: s(444), bottom: s(45) },
                    self.res.font_small,
                    pill_fg,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                // 2. Card 1 — Connection info
                draw_round_rect(
                    mem_dc,
                    RECT { left: s(16), top: s(76), right: s(452), bottom: s(214) },
                    s(10),
                    COL_WHITE,
                    COL_CARD_BORDER,
                    1,
                );

                draw_text(
                    mem_dc,
                    "9 位设备码",
                    RECT { left: s(30), top: s(92), right: s(104), bottom: s(118) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_text(
                    mem_dc,
                    &snap.peer_code,
                    RECT { left: s(108), top: s(88), right: s(360), bottom: s(120) },
                    self.res.font_peer,
                    COL_TEXT_PRIMARY,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                draw_text(
                    mem_dc,
                    "局域网地址",
                    RECT { left: s(30), top: s(126), right: s(104), bottom: s(150) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_text(
                    mem_dc,
                    &snap.lan_addr,
                    RECT { left: s(108), top: s(125), right: s(360), bottom: s(151) },
                    self.res.font_bold,
                    COL_TEXT_BODY,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                draw_text(
                    mem_dc,
                    "连接密码",
                    RECT { left: s(30), top: s(160), right: s(104), bottom: s(186) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_input_frame(
                    mem_dc,
                    RECT { left: s(108), top: s(159), right: s(306), bottom: s(187) },
                    s(6),
                    snap.focused_edit_id == IDC_EDIT_PIN,
                );

                let meta_line = format!(
                    "安全指纹: {}   ·   当前控制端: {}",
                    snap.fingerprint, snap.active_controllers
                );
                draw_text(
                    mem_dc,
                    &meta_line,
                    RECT { left: s(30), top: s(192), right: s(438), bottom: s(208) },
                    self.res.font_small,
                    COL_TEXT_SUBTLE,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                // 3. Card 2 — Access & Self-hosted Relay
                draw_round_rect(
                    mem_dc,
                    RECT { left: s(16), top: s(226), right: s(452), bottom: s(424) },
                    s(10),
                    COL_WHITE,
                    COL_CARD_BORDER,
                    1,
                );

                draw_text(
                    mem_dc,
                    "设备名称",
                    RECT { left: s(30), top: s(239), right: s(92), bottom: s(265) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_input_frame(
                    mem_dc,
                    RECT { left: s(96), top: s(238), right: s(294), bottom: s(266) },
                    s(6),
                    snap.focused_edit_id == IDC_EDIT_NAME,
                );

                draw_text(
                    mem_dc,
                    "端口",
                    RECT { left: s(304), top: s(239), right: s(338), bottom: s(265) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_input_frame(
                    mem_dc,
                    RECT { left: s(340), top: s(238), right: s(438), bottom: s(266) },
                    s(6),
                    snap.focused_edit_id == IDC_EDIT_PORT,
                );

                // Divider before relay block
                draw_hline(mem_dc, s(30), s(325), s(438), COL_DIVIDER);

                let relay_color = if snap.relay_online {
                    COL_GREEN
                } else if snap.relay_warn {
                    COL_AMBER
                } else {
                    COL_TEXT_SUBTLE
                };
                draw_text(
                    mem_dc,
                    &snap.relay_status_text,
                    RECT { left: s(250), top: s(331), right: s(438), bottom: s(351) },
                    self.res.font_small,
                    relay_color,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                draw_text(
                    mem_dc,
                    "中继地址",
                    RECT { left: s(30), top: s(358), right: s(92), bottom: s(384) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_input_frame(
                    mem_dc,
                    RECT { left: s(96), top: s(357), right: s(438), bottom: s(384) },
                    s(6),
                    snap.focused_edit_id == IDC_EDIT_RELAY_URL,
                );

                draw_text(
                    mem_dc,
                    "访问密钥",
                    RECT { left: s(30), top: s(390), right: s(92), bottom: s(416) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_input_frame(
                    mem_dc,
                    RECT { left: s(96), top: s(389), right: s(266), bottom: s(416) },
                    s(6),
                    snap.focused_edit_id == IDC_EDIT_RELAY_KEY,
                );

                draw_text(
                    mem_dc,
                    "公钥",
                    RECT { left: s(274), top: s(390), right: s(306), bottom: s(416) },
                    self.res.font_regular,
                    COL_TEXT_MUTED,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_input_frame(
                    mem_dc,
                    RECT { left: s(308), top: s(389), right: s(438), bottom: s(416) },
                    s(6),
                    snap.focused_edit_id == IDC_EDIT_RELAY_PUBKEY,
                );

                // 4. Card 3 — Service & Config file bar
                draw_round_rect(
                    mem_dc,
                    RECT { left: s(16), top: s(434), right: s(452), bottom: s(480) },
                    s(10),
                    COL_WHITE,
                    COL_CARD_BORDER,
                    1,
                );
                let svc_dot_col = if snap.svc_running {
                    COL_GREEN
                } else if snap.svc_installed {
                    COL_AMBER
                } else {
                    COL_TEXT_SUBTLE
                };
                draw_dot(mem_dc, s(30), s(453), s(8), svc_dot_col);
                draw_text(
                    mem_dc,
                    &format!("系统服务: {}", snap.svc_state_text),
                    RECT { left: s(44), top: s(444), right: s(240), bottom: s(470) },
                    self.res.font_regular,
                    COL_TEXT_BODY,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                // 5. Inline toast strip
                if let Some((msg, is_err)) = snap.toast {
                    draw_text(
                        mem_dc,
                        &msg,
                        RECT { left: s(18), top: s(483), right: s(450), bottom: s(501) },
                        self.res.font_small,
                        if is_err { COL_RED } else { COL_GREEN },
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                } else {
                    draw_text(
                        mem_dc,
                        "关闭或最小化窗口均自动驻留系统托盘 · 支持直接编辑 deskhub-agent.json",
                        RECT { left: s(18), top: s(483), right: s(450), bottom: s(501) },
                        self.res.font_small,
                        COL_TEXT_SUBTLE,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                    );
                }

                let _ = BitBlt(hdc, 0, 0, w, h, Some(mem_dc), 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                let _ = DeleteObject(HGDIOBJ(mem_bmp.0));
                let _ = DeleteDC(mem_dc);
                let _ = EndPaint(self.hwnd, &ps);
            }
        }

        fn paint_owner_button(&self, dis: &DRAWITEMSTRUCT) {
            let id = dis.CtlID as i32;
            let pressed = (dis.itemState.0 & ODS_SELECTED.0) != 0;
            let disabled = (dis.itemState.0 & ODS_DISABLED.0) != 0;
            let focused = (dis.itemState.0 & ODS_FOCUS.0) != 0;

            let is_primary = id == IDC_BTN_SAVE;
            let (bg, border, fg) = if is_primary {
                if pressed {
                    (COL_BLUE_PRESSED, COL_BLUE_PRESSED, COL_WHITE)
                } else {
                    (COL_BLUE, COL_BLUE, COL_WHITE)
                }
            } else if pressed {
                (COL_BTN_SEC_PRESSED, COL_INPUT_BORDER, COL_TEXT_PRIMARY)
            } else if focused {
                (COL_WHITE, COL_BLUE, COL_TEXT_PRIMARY)
            } else {
                (COL_WHITE, COL_INPUT_BORDER, COL_TEXT_BODY)
            };

            let bg_outer = match id {
                IDC_BTN_RELOAD | IDC_BTN_KICK_ALL | IDC_BTN_HIDE | IDC_BTN_SAVE => self.res.brush_bg,
                _ => self.res.brush_white,
            };

            let label = get_text(dis.hwndItem);
            let font = if is_primary {
                self.res.font_bold
            } else {
                self.res.font_regular
            };

            unsafe {
                let _ = FillRect(dis.hDC, &dis.rcItem, bg_outer);
                let r = self.scale(6);
                let rc = RECT {
                    left: dis.rcItem.left,
                    top: dis.rcItem.top,
                    right: dis.rcItem.right,
                    bottom: dis.rcItem.bottom,
                };
                draw_round_rect(dis.hDC, rc, r, bg, border, 1);
                SetBkMode(dis.hDC, TRANSPARENT);
                draw_text(
                    dis.hDC,
                    &label,
                    rc,
                    font,
                    if disabled { COL_TEXT_SUBTLE } else { fg },
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        }
    }

    unsafe fn draw_round_rect(
        hdc: HDC,
        rc: RECT,
        radius: i32,
        fill: COLORREF,
        border: COLORREF,
        border_w: i32,
    ) {
        unsafe {
            let brush = CreateSolidBrush(fill);
            let pen = CreatePen(PS_SOLID, border_w, border);
            let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
            let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius * 2, radius * 2);
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }

    unsafe fn draw_input_frame(hdc: HDC, rc: RECT, radius: i32, focused: bool) {
        let border = if focused { COL_BLUE } else { COL_INPUT_BORDER };
        let bw = if focused { 2 } else { 1 };
        unsafe {
            draw_round_rect(hdc, rc, radius, COL_WHITE, border, bw);
        }
    }

    unsafe fn draw_hline(hdc: HDC, x1: i32, y: i32, x2: i32, color: COLORREF) {
        unsafe {
            let pen = CreatePen(PS_SOLID, 1, color);
            let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = MoveToEx(hdc, x1, y, None);
            let _ = LineTo(hdc, x2, y);
            SelectObject(hdc, old_p);
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }

    unsafe fn draw_dot(hdc: HDC, x: i32, y: i32, d: i32, color: COLORREF) {
        unsafe {
            let brush = CreateSolidBrush(color);
            let pen = CreatePen(PS_SOLID, 1, color);
            let old_b = SelectObject(hdc, HGDIOBJ(brush.0));
            let old_p = SelectObject(hdc, HGDIOBJ(pen.0));
            let _ = Ellipse(hdc, x, y, x + d, y + d);
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = DeleteObject(HGDIOBJ(pen.0));
        }
    }

    unsafe fn draw_text(
        hdc: HDC,
        text: &str,
        mut rc: RECT,
        font: HFONT,
        color: COLORREF,
        flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
    ) {
        let mut w: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let old_f = SelectObject(hdc, HGDIOBJ(font.0));
            SetTextColor(hdc, color);
            let _ = DrawTextW(hdc, &mut w, &mut rc, flags);
            SelectObject(hdc, old_f);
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

    fn show_and_focus_window(hwnd: HWND) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    fn load_embedded_icon(hinst: HINSTANCE, size: i32) -> HICON {
        unsafe {
            if let Ok(h) = LoadImageW(
                Some(hinst),
                PCWSTR(std::ptr::without_provenance(1)),
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTCOLOR,
            ) && !h.0.is_null()
            {
                return HICON(h.0);
            }
        }
        create_fallback_hicon()
    }

    /// Fallback 32×32 emerald squircle icon used only if the `.rc` icon resource is absent.
    fn create_fallback_hicon() -> HICON {
        const SIZE: i32 = 32;
        let mut pixels = vec![0u32; (SIZE * SIZE) as usize];
        for y in 0..SIZE {
            for x in 0..SIZE {
                let fx = x as f32 + 0.5 - 16.0;
                let fy = y as f32 + 0.5 - 16.0;
                let qx = fx.abs() - 8.5;
                let qy = fy.abs() - 8.5;
                let dist = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - 6.5;
                if dist <= 0.5 {
                    let alpha = ((0.5 - dist).clamp(0.0, 1.0) * 255.0) as u32;
                    let t = (y as f32) / 32.0;
                    let r = (16.0 + (5.0 - 16.0) * t) as u32;
                    let g = (185.0 + (150.0 - 185.0) * t) as u32;
                    let b = (129.0 + (105.0 - 129.0) * t) as u32;
                    let in_frame = (7..=24).contains(&x)
                        && (8..=20).contains(&y)
                        && !((9..=22).contains(&x) && (10..=18).contains(&y));
                    let in_stand = ((14..=17).contains(&x) && (21..=23).contains(&y))
                        || ((11..=20).contains(&x) && y == 24);
                    pixels[(y * SIZE + x) as usize] = if in_frame || in_stand {
                        (alpha << 24) | 0x00FF_FFFF
                    } else {
                        (alpha << 24) | (r << 16) | (g << 8) | b
                    };
                }
            }
        }
        unsafe {
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: SIZE,
                    biHeight: -SIZE,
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

    /// Lock-free popup menu display: takes a pure owned `UiSnapshot` so ZERO mutexes are held
    /// while `TrackPopupMenu` runs its nested Win32 modal message loop.
    fn show_tray_menu(hwnd: HWND, snap: &UiSnapshot) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            let append = |id: usize, flags, label: &str| {
                let w = encode_w(label);
                let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
            };

            append(IDM_OPEN, MF_STRING, "打开 DeskHub Agent 面板");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append(IDM_COPY_CODE, MF_STRING, &format!("复制 9 位设备码 ({})", snap.peer_code));
            append(IDM_COPY_LAN, MF_STRING, &format!("复制局域网地址 ({})", snap.lan_addr));
            append(IDM_COPY_PIN, MF_STRING, "复制连接密码");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append(IDM_OPEN_CFG, MF_STRING, "编辑配置文件 (deskhub-agent.json)");
            append(IDM_RELOAD_CFG, MF_STRING, "重新加载配置文件");
            let kick_flags = if snap.active_controllers > 0 {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            append(
                IDM_KICK_ALL,
                kick_flags,
                &format!("断开所有控制端 (当前 {} 个)", snap.active_controllers),
            );
            let svc_label = if snap.svc_installed {
                "卸载 Windows 系统服务 (管理员)"
            } else {
                "安装 Windows 系统服务 (锁屏 / UAC)"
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
            // Microsoft KB Q135788: ensures menu closes cleanly on click-outside
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }

    fn make_font(dpi: u32, pt: f32, weight: u32) -> HFONT {
        let height = -((pt * dpi as f32) / 72.0).round() as i32;
        let face = encode_w("Microsoft YaHei UI");
        let mut face_arr = [0u16; 32];
        let copy_len = face.len().min(32);
        face_arr[..copy_len].copy_from_slice(&face[..copy_len]);
        unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                weight as i32,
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

    fn apply_dwm_light_titlebar(hwnd: HWND) {
        unsafe {
            let dark: i32 = 0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );
            let caption: u32 = COL_WHITE.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &caption as *const _ as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
            let text_col: u32 = COL_TEXT_PRIMARY.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                &text_col as *const _ as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
            let border: u32 = COL_CARD_BORDER.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &border as *const _ as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
    }

    fn build_controls(
        hwnd: HWND,
        hinst: HINSTANCE,
        dpi: u32,
        font_reg: HFONT,
        font_bold: HFONT,
        svc_installed: bool,
    ) -> UiControls {
        let s = |v: i32| (v * dpi as i32) / 96;
        let apply_font = |ctrl: HWND, f: HFONT| unsafe {
            let _ = SendMessageW(ctrl, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
        };

        let make_ctrl = |class: &str,
                         text: &str,
                         style: WINDOW_STYLE,
                         x: i32,
                         y: i32,
                         w: i32,
                         h: i32,
                         id: i32,
                         bold: bool|
         -> HWND {
            let cls_w = encode_w(class);
            let txt_w = encode_w(text);
            let ctrl = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(cls_w.as_ptr()),
                    PCWSTR(txt_w.as_ptr()),
                    style,
                    s(x),
                    s(y),
                    s(w),
                    s(h),
                    Some(hwnd),
                    Some(HMENU(id as isize as *mut c_void)),
                    Some(hinst),
                    None,
                )
                .unwrap_or_default()
            };
            apply_font(ctrl, if bold { font_bold } else { font_reg });
            ctrl
        };

        // Flat borderless EDIT placed inside painted rounded white frames (zero Win95 3D bevels)
        let edit_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
        let btn_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32);
        let chk_style = WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);

        // Card 1 controls
        make_ctrl("BUTTON", "复制", btn_style, 368, 92, 70, 26, IDC_BTN_COPY_CODE, false);
        make_ctrl("BUTTON", "复制", btn_style, 368, 125, 70, 26, IDC_BTN_COPY_LAN, false);
        let edit_pin = make_ctrl("EDIT", "", edit_style, 114, 164, 186, 18, IDC_EDIT_PIN, true);
        make_ctrl("BUTTON", "重置", btn_style, 312, 159, 52, 28, IDC_BTN_REGEN_PIN, false);
        make_ctrl("BUTTON", "复制", btn_style, 368, 159, 70, 28, IDC_BTN_COPY_PIN, false);

        // Card 2 controls
        let edit_name = make_ctrl("EDIT", "", edit_style, 102, 243, 186, 18, IDC_EDIT_NAME, false);
        let edit_port = make_ctrl(
            "EDIT",
            "",
            edit_style | WINDOW_STYLE(ES_NUMBER as u32),
            346,
            243,
            86,
            18,
            IDC_EDIT_PORT,
            false,
        );

        let chk_discovery = make_ctrl("BUTTON", "局域网自动发现", chk_style, 30, 275, 184, 20, IDC_CHK_DISCOVERY, false);
        let chk_lan_only = make_ctrl("BUTTON", "仅限局域网直连", chk_style, 232, 275, 204, 20, IDC_CHK_LAN_ONLY, false);
        let chk_audio = make_ctrl("BUTTON", "回传系统音频", chk_style, 30, 299, 184, 20, IDC_CHK_AUDIO, false);
        let chk_auto_vdd = make_ctrl("BUTTON", "无屏自动挂载虚拟屏", chk_style, 232, 299, 204, 20, IDC_CHK_AUTO_VDD, false);

        let chk_relay = make_ctrl("BUTTON", "启用自建中继 (deskhub-relay)", chk_style, 30, 331, 214, 20, IDC_CHK_RELAY, false);
        let edit_relay_url = make_ctrl("EDIT", "", edit_style, 102, 362, 330, 18, IDC_EDIT_RELAY_URL, false);
        let edit_relay_key = make_ctrl("EDIT", "", edit_style, 102, 394, 158, 18, IDC_EDIT_RELAY_KEY, false);
        let edit_relay_pubkey = make_ctrl("EDIT", "", edit_style, 314, 394, 118, 18, IDC_EDIT_RELAY_PUBKEY, false);

        // Card 3 controls
        let btn_svc_toggle = make_ctrl(
            "BUTTON",
            if svc_installed { "卸载服务" } else { "安装服务" },
            btn_style,
            246,
            444,
            92,
            26,
            IDC_BTN_SVC_TOGGLE,
            false,
        );
        make_ctrl("BUTTON", "编辑配置", btn_style, 344, 444, 94, 26, IDC_BTN_OPEN_CFG, false);

        // Footer bar controls
        make_ctrl("BUTTON", "重载配置", btn_style, 16, 504, 78, 30, IDC_BTN_RELOAD, false);
        make_ctrl("BUTTON", "断开控制", btn_style, 100, 504, 78, 30, IDC_BTN_KICK_ALL, false);
        make_ctrl("BUTTON", "隐藏到托盘", btn_style, 246, 504, 96, 30, IDC_BTN_HIDE, false);
        make_ctrl("BUTTON", "保存并生效", btn_style, 348, 504, 104, 30, IDC_BTN_SAVE, true);

        UiControls {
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
            btn_svc_toggle,
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const AppController;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        let ctrl = unsafe { &*ptr };

        if ctrl.taskbar_created_msg != 0 && msg == ctrl.taskbar_created_msg {
            let snap = ctrl.build_snapshot();
            let tip = format!("DeskHub Agent | ID: {} | {}", snap.peer_code, snap.header_pill);
            add_tray_icon(hwnd, ctrl.res.icon_small, &tip);
            return LRESULT(0);
        }

        match msg {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                ctrl.paint_window();
                return LRESULT(0);
            }
            WM_DRAWITEM => {
                let dis_ptr = lparam.0 as *const DRAWITEMSTRUCT;
                if !dis_ptr.is_null() {
                    ctrl.paint_owner_button(unsafe { &*dis_ptr });
                    return LRESULT(1);
                }
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetBkColor(hdc, COL_WHITE);
                    SetTextColor(hdc, COL_TEXT_PRIMARY);
                }
                return LRESULT(ctrl.res.brush_white.0 as isize);
            }
            WM_SHOW_EXISTING => {
                show_and_focus_window(hwnd);
                ctrl.refresh_live_status();
                return LRESULT(0);
            }
            WM_TRAY_CALLBACK => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                match ev {
                    WM_LBUTTONDBLCLK | WM_LBUTTONUP => {
                        show_and_focus_window(hwnd);
                        ctrl.refresh_live_status();
                    }
                    WM_RBUTTONUP => {
                        // Snapshot lock-free BEFORE TrackPopupMenu enters modal message loop!
                        let snap = ctrl.build_snapshot();
                        show_tray_menu(hwnd, &snap);
                    }
                    _ => {}
                }
                return LRESULT(0);
            }
            WM_TIMER => {
                if wparam.0 == TIMER_REFRESH_ID {
                    ctrl.refresh_live_status();
                }
                return LRESULT(0);
            }
            WM_SYSCOMMAND => {
                if (wparam.0 & 0xFFF0) == SC_MINIMIZE as usize {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    return LRESULT(0);
                }
            }
            WM_COMMAND => {
                let cmd_id = (wparam.0 & 0xFFFF) as i32;
                let notify_code = ((wparam.0 >> 16) & 0xFFFF) as u32;

                // Track flat input focus ring without holding any lock
                if notify_code == EN_SETFOCUS {
                    ctrl.set_focused_edit(cmd_id);
                    return LRESULT(0);
                }
                if notify_code == EN_KILLFOCUS {
                    ctrl.set_focused_edit(0);
                    return LRESULT(0);
                }

                // Ignore non-click notifications from child EDIT controls
                if lparam.0 != 0 && notify_code != 0 {
                    return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
                }

                let cmd_usize = cmd_id as usize;
                match cmd_id {
                    IDC_BTN_COPY_CODE => {
                        let code = ctrl.current_config().formatted_peer_code();
                        let _ = clipboard::write_clipboard_text(&code);
                        ctrl.set_toast(format!("✓ 已复制 9 位设备码: {code}"), false);
                    }
                    IDC_BTN_COPY_LAN => {
                        let addr = ctrl.primary_lan_addr();
                        let _ = clipboard::write_clipboard_text(&addr);
                        ctrl.set_toast(format!("✓ 已复制局域网地址: {addr}"), false);
                    }
                    IDC_BTN_COPY_PIN => {
                        let pin = get_text(ctrl.controls.edit_pin).trim().to_owned();
                        let _ = clipboard::write_clipboard_text(&pin);
                        ctrl.set_toast("✓ 已复制连接密码", false);
                    }
                    IDC_BTN_REGEN_PIN => {
                        let new_pin = generate_random_pin(8);
                        set_text(ctrl.controls.edit_pin, &new_pin);
                        ctrl.set_toast("已生成新密码，请点击「保存并生效」", false);
                    }
                    IDC_BTN_RELOAD => ctrl.reload_from_disk(),
                    IDC_BTN_OPEN_CFG => ctrl.open_config_file(),
                    IDC_BTN_KICK_ALL => ctrl.kick_all_controllers(),
                    id if id == IDC_BTN_SAVE || id == IDOK.0 => ctrl.save_form_and_apply(),
                    IDC_BTN_HIDE => unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    },
                    IDC_BTN_SVC_TOGGLE => ctrl.handle_toggle_service(),
                    _ => match cmd_usize {
                        IDM_OPEN => {
                            show_and_focus_window(hwnd);
                            ctrl.refresh_live_status();
                        }
                        IDM_COPY_CODE => {
                            let code = ctrl.current_config().formatted_peer_code();
                            let _ = clipboard::write_clipboard_text(&code);
                        }
                        IDM_COPY_LAN => {
                            let addr = ctrl.primary_lan_addr();
                            let _ = clipboard::write_clipboard_text(&addr);
                        }
                        IDM_COPY_PIN => {
                            let pin = ctrl.current_config().security_pin;
                            let _ = clipboard::write_clipboard_text(&pin);
                        }
                        IDM_OPEN_CFG => ctrl.open_config_file(),
                        IDM_RELOAD_CFG => ctrl.reload_from_disk(),
                        IDM_KICK_ALL => ctrl.kick_all_controllers(),
                        IDM_SVC_TOGGLE => ctrl.handle_toggle_service(),
                        IDM_EXIT => unsafe {
                            let _ = DestroyWindow(hwnd);
                        },
                        _ => {}
                    },
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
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
                ctrl.stop_runtime_for_exit();
                unsafe {
                    if !ctrl.res.icon_large.0.is_null() {
                        let _ = DestroyIcon(ctrl.res.icon_large);
                    }
                    if !ctrl.res.icon_small.0.is_null() {
                        let _ = DestroyIcon(ctrl.res.icon_small);
                    }
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.font_title.0));
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.font_peer.0));
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.font_bold.0));
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.font_regular.0));
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.font_small.0));
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.brush_white.0));
                    let _ = DeleteObject(HGDIOBJ(ctrl.res.brush_bg.0));
                    PostQuitMessage(0);
                }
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

        let svc_status = service::query_service_status();
        let (effective_dir, tokio_rt, runtime) = if svc_status.running {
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
        let icon_large = load_embedded_icon(hinst, 64);
        let icon_small = load_embedded_icon(hinst, 32);
        let brush_bg = unsafe { CreateSolidBrush(COL_BG) };
        let brush_white = unsafe { CreateSolidBrush(COL_WHITE) };

        let class_name = encode_w("DeskHubAgentTrayWndClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hIcon: icon_large,
            hIconSm: icon_small,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            hbrBackground: brush_bg,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            RegisterClassExW(&wc);
        }

        let title = encode_w(&format!("DeskHub Agent v{AGENT_VERSION}"));
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title.as_ptr()),
                style,
                100,
                100,
                500,
                600,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| format!("创建原生托盘窗口失败: {e}"))?
        };

        apply_dwm_light_titlebar(hwnd);

        // Compute exact outer window dimensions so client area is pixel-exact across all DPIs
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let desired_cw = (CLIENT_W * dpi as i32) / 96;
        let desired_ch = (CLIENT_H * dpi as i32) / 96;
        let (win_w, win_h) = unsafe {
            let mut wr = RECT::default();
            let mut cr = RECT::default();
            let _ = GetWindowRect(hwnd, &mut wr);
            let _ = GetClientRect(hwnd, &mut cr);
            let nc_w = (wr.right - wr.left) - (cr.right - cr.left);
            let nc_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
            (desired_cw + nc_w, desired_ch + nc_h)
        };
        let scr_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let scr_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        let pos_x = ((scr_w - win_w) / 2).max(20);
        let pos_y = ((scr_h - win_h) / 2).max(20);
        unsafe {
            let _ = SetWindowPos(hwnd, None, pos_x, pos_y, win_w, win_h, SWP_NOZORDER);
        }

        let font_title = make_font(dpi, 12.0, FW_SEMIBOLD.0);
        let font_peer = make_font(dpi, 15.0, FW_BOLD.0);
        let font_bold = make_font(dpi, 9.0, FW_SEMIBOLD.0);
        let font_regular = make_font(dpi, 9.0, FW_NORMAL.0);
        let font_small = make_font(dpi, 8.0, FW_NORMAL.0);

        let controls = build_controls(
            hwnd,
            hinst,
            dpi,
            font_regular,
            font_bold,
            svc_status.installed,
        );

        let taskbar_msg_w = encode_w("TaskbarCreated");
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_msg_w.as_ptr())) };

        let controller = Box::new(AppController {
            hwnd,
            dpi,
            taskbar_created_msg,
            res: UiResources {
                icon_large,
                icon_small,
                font_title,
                font_peer,
                font_bold,
                font_regular,
                font_small,
                brush_white,
                brush_bg,
            },
            controls,
            slot: Mutex::new(RuntimeSlot {
                data_dir: effective_dir,
                _service_companion_mode: svc_status.running,
                _tokio_rt: tokio_rt,
                runtime,
                toast: None,
                focused_edit_id: 0,
                last_svc_installed: svc_status.installed,
            }),
        });

        let ctrl_ptr = Box::into_raw(controller);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctrl_ptr as isize);
            (*ctrl_ptr).populate_form();
        }
        add_tray_icon(hwnd, icon_small, "DeskHub Agent");
        unsafe {
            (*ctrl_ptr).refresh_live_status();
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
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ctrl_ptr));
        }
        Ok(())
    }
}
