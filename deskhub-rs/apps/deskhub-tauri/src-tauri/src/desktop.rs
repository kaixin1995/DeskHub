//! Windows 桌面外壳能力：系统托盘（红线 #31）、关闭异步状态机（红线 #27）、
//! 沉浸全屏 1:1 窗口还原（红线 #28）、独立会话窗口拆出与全局热键（F11 / Ctrl+Alt+Shift+F）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use parking_lot::Mutex;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

use crate::AppState;

pub const WINDOWS_WEBVIEW2_BROWSER_ARGS: &str = "--autoplay-policy=no-user-gesture-required --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,DCompPresenter --disable-direct-composition-video-overlays";

#[derive(Debug, Clone, Copy)]
pub struct PreFullscreenBounds {
    pub was_maximized: bool,
    pub origin_monitor: Option<deskhub_win32::MonitorMetrics>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub struct DesktopShellState {
    pub allow_close: AtomicBool,
    pub is_closing: AtomicBool,
    pub pre_fullscreen: Mutex<HashMap<String, PreFullscreenBounds>>,
    /// 独立拆出窗口标签 → `(protocol, session_id)`，用于关闭窗口时自动断开底层会话防后台泄漏。
    pub detached_sessions: Mutex<HashMap<String, (String, uuid::Uuid)>>,
    pub webview2_data_dir: Mutex<PathBuf>,
}

impl DesktopShellState {
    pub fn new(webview2_data_dir: PathBuf) -> Self {
        Self {
            allow_close: AtomicBool::new(false),
            is_closing: AtomicBool::new(false),
            pre_fullscreen: Mutex::new(HashMap::new()),
            detached_sessions: Mutex::new(HashMap::new()),
            webview2_data_dir: Mutex::new(webview2_data_dir),
        }
    }
}

std::thread_local! {
    static MAIN_THREAD_HOTKEY_MGR: std::cell::RefCell<Option<GlobalHotKeyManager>> = const { std::cell::RefCell::new(None) };
}

pub fn resolve_webview2_user_data_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            let portable = dir.join("data").join("webview2");
            if std::fs::create_dir_all(&portable).is_ok() {
                return portable;
            }
        }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local_dir = PathBuf::from(local).join("DeskHub").join("webview2");
        if std::fs::create_dir_all(&local_dir).is_ok() {
            return local_dir;
        }
    }
    let fallback = std::env::temp_dir().join(format!("deskhub-webview2-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

pub fn try_build_main_window(
    app: &AppHandle,
    custom_data_dir: Option<PathBuf>,
) -> Result<tauri::WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window("main") {
        return Ok(existing);
    }
    let mut builder = if let Some(cfg) = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
    {
        WebviewWindowBuilder::from_config(app, cfg).map_err(|e| e.to_string())?
    } else {
        WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
            .title(format!("DeskHub v{}", env!("CARGO_PKG_VERSION")))
            .inner_size(1380.0, 860.0)
            .min_inner_size(960.0, 620.0)
            .resizable(true)
            .decorations(false)
    };
    builder = builder.disable_drag_drop_handler();
    #[cfg(target_os = "windows")]
    {
        builder = builder.additional_browser_args(WINDOWS_WEBVIEW2_BROWSER_ARGS);
    }
    if let Some(dir) = custom_data_dir {
        let _ = std::fs::create_dir_all(&dir);
        builder = builder.data_directory(dir);
    }
    builder.build().map_err(|e| e.to_string())
}

pub fn is_transient_webview2_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("0x80070490")
        || lower.contains("0x800700aa")
        || lower.contains("0x80070020")
        || lower.contains("0x80080005")
        || lower.contains("0x800705b4")
        || lower.contains("0x80004004")
        || lower.contains("0x8007139f")
        || lower.contains("webview2 error")
}

/// 初始化系统托盘（红线 #31：仅关闭驻留策略可隐藏到托盘，最小化绝不进托盘）。
pub fn setup_tray_icon(app: &AppHandle) -> Result<(), String> {
    let show_item = MenuItem::with_id(app, "tray_show", "显示 DeskHub", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let quit_item = MenuItem::with_id(app, "tray_quit", "退出 DeskHub", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item]).map_err(|e| e.to_string())?;

    let mut builder = TrayIconBuilder::with_id("deskhub-tray")
        .menu(&menu)
        .tooltip(format!(
            "DeskHub v{} — 远程桌面与 Linux AI 运维工作台",
            env!("CARGO_PKG_VERSION")
        ))
        .on_menu_event(|app, ev| match ev.id().as_ref() {
            "tray_show" => restore_main_window(app),
            "tray_quit" => force_exit_app(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                restore_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder.build(app).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn restore_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

/// 红线 #9/#27/#31：统一安全退出链路（先启 1.5s 看门狗防僵尸残留，再释放全部 RDP/SSH/KRP 会话后干净退出）。
pub fn force_exit_app(app: &AppHandle) {
    if let Some(shell) = app.try_state::<DesktopShellState>() {
        if shell.is_closing.swap(true, Ordering::SeqCst) {
            return;
        }
        shell.allow_close.store(true, Ordering::SeqCst);
    }
    // 红线 #9：明确 1.5s 宽限超时兜底退出，绝不因远端 socket 卡死留下僵尸进程锁 exe 文件
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        std::process::exit(0);
    });
    if let Some(state) = app.try_state::<AppState>() {
        state.web_server.kick_all_sessions();
        state.runtime.disconnect_all();
    }
    app.exit(0);
}

/// 注册全局热键 `Ctrl+Alt+Shift+F`（全屏切换，仅投递给当前获焦的 DeskHub 窗口）。
pub fn setup_global_hotkeys(app: &AppHandle) {
    let Ok(mgr) = GlobalHotKeyManager::new() else {
        tracing::warn!("GlobalHotKeyManager unavailable");
        return;
    };
    let toggle_fs = HotKey::new(
        Some(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT),
        Code::KeyF,
    );
    let fs_id = toggle_fs.id();
    if let Err(e) = mgr.register(toggle_fs) {
        tracing::warn!(?e, "Failed to register Ctrl+Alt+Shift+F global hotkey");
        return;
    }

    MAIN_THREAD_HOTKEY_MGR.with(|slot| {
        *slot.borrow_mut() = Some(mgr);
    });

    let handle = app.clone();
    std::thread::Builder::new()
        .name("deskhub-hotkey-loop".into())
        .spawn(move || {
            let rx = GlobalHotKeyEvent::receiver();
            while let Ok(ev) = rx.recv() {
                if ev.state == HotKeyState::Pressed && ev.id == fs_id {
                    for win in handle.webview_windows().values() {
                        if win.is_focused().unwrap_or(false) {
                            let _ = handle.emit_to(win.label(), "deskhub://hotkey", "toggle-fullscreen");
                            break;
                        }
                    }
                }
            }
        })
        .ok();
}

/// 红线 #28：沉浸全屏进入/退出，严格在主 UI 线程同步执行，杜绝多屏 `unmaximize -> SW_RESTORE`
/// 瞬间跳回第一屏的竞态，并 1:1 还原全屏前所在显示器、最大化状态与窗口坐标。
pub async fn set_window_immersive_fullscreen(
    window: &tauri::WebviewWindow,
    enabled: bool,
    monitor_index: Option<usize>,
) -> Result<(), String> {
    let win = window.clone();
    let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    window
        .run_on_main_thread(move || {
            let res = apply_immersive_fullscreen_on_main_thread(&win, enabled, monitor_index);
            let _ = tx.send(res);
        })
        .map_err(|e| format!("调度主线程全屏切换失败：{e}"))?;
    rx.await
        .map_err(|_| "主线程全屏切换任务意外中止".to_string())?
}

fn apply_immersive_fullscreen_on_main_thread(
    window: &tauri::WebviewWindow,
    enabled: bool,
    monitor_index: Option<usize>,
) -> Result<(), String> {
    let shell = window.state::<DesktopShellState>();
    let label = window.label().to_string();

    #[cfg(target_os = "windows")]
    let raw_hwnd = window.hwnd().map(|h| h.0 as isize).unwrap_or(0);
    #[cfg(not(target_os = "windows"))]
    let raw_hwnd: isize = 0;

    if enabled {
        if window.is_fullscreen().unwrap_or(false) {
            return Ok(());
        }

        // 1) 在调用 unmaximize 之前先锁定窗口当前真实所在的显示器与外框坐标！
        //    原因：若窗口原本在副屏最大化，直接 unmaximize() 会触发 SW_RESTORE 把窗口瞬移回主屏 rcNormalPosition，
        //    导致后续 set_fullscreen(true) 错把主屏当成当前显示器。
        let was_maximized =
            deskhub_win32::is_window_maximized_hwnd(raw_hwnd) || window.is_maximized().unwrap_or(false);
        let origin_monitor = deskhub_win32::monitor_from_hwnd(raw_hwnd);
        let (x, y, width, height) = if let Some(rc) = deskhub_win32::window_rect_from_hwnd(raw_hwnd) {
            (rc.left, rc.top, rc.width().max(320), rc.height().max(240))
        } else {
            let pos = window.outer_position().unwrap_or(PhysicalPosition::new(80, 60));
            let size = window.outer_size().unwrap_or(PhysicalSize::new(1380, 860));
            (pos.x, pos.y, size.width.max(320), size.height.max(240))
        };

        // 2) 解析目标显示器（与 SettingsView 的 runtimeInfo.monitors 使用完全一致的 EnumDisplayMonitors 列表）
        let target_monitor = if let Some(idx) = monitor_index {
            deskhub_win32::get_all_monitors()
                .get(idx)
                .copied()
                .or(origin_monitor)
        } else {
            origin_monitor
        };

        shell.pre_fullscreen.lock().entry(label).or_insert(PreFullscreenBounds {
            was_maximized,
            origin_monitor,
            x,
            y,
            width,
            height,
        });

        // 3) 若全屏前为最大化，先在主线程同步解除最大化，避免 tao 的 WindowFlags::MAXIMIZED 与无边框全屏冲突
        if was_maximized {
            let _ = window.unmaximize();
        }

        // 4) 无论是否跨屏或刚解除最大化，都先以同步 SetWindowPos 将窗口 100% 居中落入 target_monitor 内部，
        //    确保紧接着的 set_fullscreen(true) 内部 MonitorFromWindow 必然锁定 target_monitor！
        if let Some(target) = target_monitor {
            let (cx, cy, cw, ch) = deskhub_win32::compute_centered_interior_rect(
                target.bounds,
                width as i32,
                height as i32,
            );
            let _ = deskhub_win32::set_window_rect_sync(raw_hwnd, cx, cy, cw, ch, false);
            // 跨不同 DPI 显示器时二次校准，避免首帧 WM_DPICHANGED 把窗口边缘推回相邻屏幕
            let _ = deskhub_win32::set_window_rect_sync(raw_hwnd, cx, cy, cw, ch, false);
        }

        // 5) 在主线程同步进入无边框沉浸全屏（触发 tao 隐藏任务栏 + 清除标题栏边框）
        window.set_fullscreen(true).map_err(|e| e.to_string())?;

        // 6) 再次同步贴合目标显示器精确物理边界（兜底混合 DPI 多屏 100%/125%/150%/200% 严丝合缝）
        if let Some(target) = target_monitor {
            let _ = deskhub_win32::set_window_rect_sync(
                raw_hwnd,
                target.bounds.left,
                target.bounds.top,
                target.bounds.width() as i32,
                target.bounds.height() as i32,
                true,
            );
        }
    } else {
        window.set_fullscreen(false).map_err(|e| e.to_string())?;
        if let Some(prev) = shell.pre_fullscreen.lock().remove(&label) {
            if prev.was_maximized {
                // 先将还原后的窗口同步放回原显示器工作区内部，再最大化，确保精准回到原显示器（如副屏）！
                if let Some(orig) = prev.origin_monitor {
                    let (cx, cy, cw, ch) = deskhub_win32::compute_centered_interior_rect(
                        orig.working_area,
                        prev.width as i32,
                        prev.height as i32,
                    );
                    let _ = deskhub_win32::set_window_rect_sync(raw_hwnd, cx, cy, cw, ch, false);
                    let _ = deskhub_win32::set_window_rect_sync(raw_hwnd, cx, cy, cw, ch, false);
                }
                let _ = window.maximize();
            } else if raw_hwnd != 0 {
                let _ = deskhub_win32::set_window_rect_sync(
                    raw_hwnd,
                    prev.x,
                    prev.y,
                    prev.width as i32,
                    prev.height as i32,
                    true,
                );
                let _ = deskhub_win32::set_window_rect_sync(
                    raw_hwnd,
                    prev.x,
                    prev.y,
                    prev.width as i32,
                    prev.height as i32,
                    true,
                );
            } else {
                let _ = window.set_position(PhysicalPosition::new(prev.x, prev.y));
                let _ = window.set_size(PhysicalSize::new(prev.width, prev.height));
            }
        }
    }
    Ok(())
}

/// 拆出独立会话窗口（共享同一 WebView2 UserDataFolder，零断线承接 RDP/SSH/KRP 会话）。
#[allow(clippy::too_many_arguments)]
pub fn open_detached_session_window(
    app: &AppHandle,
    shell: &DesktopShellState,
    session_id: &str,
    protocol: &str,
    title: &str,
    server_id: Option<&str>,
    host: Option<&str>,
    port: Option<u16>,
    width: Option<u32>,
    height: Option<u32>,
    initial_state: Option<&str>,
    theme_pref: &str,
) -> Result<String, String> {
    let short: String = session_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    let label = format!("detached-{short}");
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.show();
        let _ = existing.unminimize();
        let _ = existing.set_focus();
        return Ok(label);
    }

    let normalized_theme = match theme_pref.trim().to_ascii_lowercase().as_str() {
        "light" => "light",
        "system" => "system",
        _ => "dark",
    };

    let mut query = format!(
        "index.html?detached=1&sessionId={}&protocol={}&title={}&theme={}",
        url_encode_basic(session_id),
        url_encode_basic(protocol),
        url_encode_basic(title),
        normalized_theme,
    );
    if let Some(st) = initial_state.filter(|v| !v.is_empty()) {
        query.push_str("&state=");
        query.push_str(&url_encode_basic(st));
    }
    if let Some(s) = server_id.filter(|v| !v.is_empty()) {
        query.push_str("&serverId=");
        query.push_str(&url_encode_basic(s));
    }
    if let Some(h) = host.filter(|v| !v.is_empty()) {
        query.push_str("&host=");
        query.push_str(&url_encode_basic(h));
    }
    if let Some(p) = port.filter(|&v| v > 0) {
        query.push_str(&format!("&port={p}"));
    }
    if let Some(w) = width.filter(|&v| v > 0) {
        query.push_str(&format!("&width={w}"));
    }
    if let Some(h) = height.filter(|&v| v > 0) {
        query.push_str(&format!("&height={h}"));
    }

    let bg = match normalized_theme {
        "light" => tauri::window::Color(255, 255, 255, 255),
        "system" => {
            let is_light = app
                .get_webview_window("main")
                .and_then(|w| w.theme().ok())
                .is_some_and(|t| matches!(t, tauri::Theme::Light));
            if is_light {
                tauri::window::Color(255, 255, 255, 255)
            } else {
                tauri::window::Color(10, 10, 12, 255)
            }
        }
        _ => tauri::window::Color(10, 10, 12, 255),
    };

    let wv2_dir = shell.webview2_data_dir.lock().clone();
    let mut builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::App(query.into()))
        .title(format!("{title} — DeskHub"))
        .inner_size(1280.0, 800.0)
        .min_inner_size(640.0, 420.0)
        .center()
        .focused(true)
        .resizable(true)
        .decorations(false)
        .disable_drag_drop_handler()
        .background_color(bg)
        .data_directory(wv2_dir);
    builder = builder.disable_drag_drop_handler();
    #[cfg(target_os = "windows")]
    {
        builder = builder.additional_browser_args(WINDOWS_WEBVIEW2_BROWSER_ARGS);
    }
    builder.build().map_err(|e| {
        crate::log_startup(&format!("Failed to build detached window {label}: {e}"));
        e.to_string()
    })?;
    crate::log_startup(&format!(
        "Detached session window created: label={label} protocol={protocol}"
    ));
    if let Ok(sid) = uuid::Uuid::parse_str(session_id) {
        shell
            .detached_sessions
            .lock()
            .insert(label.clone(), (protocol.to_ascii_lowercase(), sid));
    }
    Ok(label)
}

fn url_encode_basic(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(*b as char),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{b:02X}");
            }
        }
    }
    out
}
