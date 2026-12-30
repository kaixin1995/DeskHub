//! Windows System Service (`DeskHubAgentService`) lifecycle + Session-0 -> Active Console
//! Session `NT AUTHORITY\SYSTEM` desktop worker supervisor.
//!
//! Why this architecture matters on Windows:
//! - Windows Services run in isolated Session 0 (cannot directly capture GPU desktop).
//! - Our Session-0 service watches `WTSGetActiveConsoleSessionId()` and spawns
//!   `deskhub-agent.exe --worker` inside the active console session (`winsta0\default`) using a
//!   duplicated `SYSTEM` token with `TokenSessionId` set to the console session.
//! - The console `SYSTEM` worker gains full access to normal desktop, Winlogon Lock Screen,
//!   UAC Secure Desktop, `SendSAS` (`Ctrl+Alt+Del`), and silent `MttVDD` virtual display setup!

use std::path::{Path, PathBuf};

pub const SERVICE_NAME: &str = "DeskHubAgentService";
pub const SERVICE_DISPLAY_NAME: &str = "DeskHub Remote Agent Service";
pub const SERVICE_DESCRIPTION: &str =
    "DeskHub 轻量化 Windows 被控端系统服务（开机自启、锁屏 Winlogon 远控、UAC 穿透与 Ctrl+Alt+Del）";
pub const WORKER_STOP_EVENT_NAME: &str = r"Global\DeskHubAgent_WorkerStop_v1";

#[derive(Debug, Clone)]
pub struct ServiceStatusSummary {
    pub installed: bool,
    pub running: bool,
    pub state_text: String,
}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0};
    use windows::Win32::Security::{
        DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, SetTokenInformation,
        TOKEN_ACCESS_MASK, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenPrimary,
        TokenSessionId,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
        RegCloseKey, RegCreateKeyExW, RegSetValueExW,
    };
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
        OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
        SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
        SERVICE_CONFIG_DESCRIPTION, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
        SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_PAUSED,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING,
        SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
        StartServiceCtrlDispatcherW, StartServiceW,
    };
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenEventW,
        OpenProcessToken, PROCESS_INFORMATION, ResetEvent, STARTUPINFOW, SetEvent,
        TerminateProcess, WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, PWSTR};

    use crate::config::{SYSTEM_DATA_DIR, sync_profile_to_system_dir};

    static SVC_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
    static SVC_STOP_FLAG: AtomicBool = AtomicBool::new(false);
    static SVC_SESSION_DIRTY: AtomicBool = AtomicBool::new(false);
    static SVC_STATUS_HANDLE_RAW: AtomicU32 = AtomicU32::new(0);

    static SVC_STATUS_HANDLE_PTR: AtomicUsize = AtomicUsize::new(0);

    fn encode_w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn is_running_as_admin() -> bool {
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elev = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut _ as *mut c_void),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        }
    }

    pub fn relaunch_elevated_for_arg(arg: &str, data_dir: &Path) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
        let verb = encode_w("runas");
        let file = encode_w(&exe.to_string_lossy());
        let params = encode_w(&format!(
            "{arg} --data-dir \"{}\"",
            data_dir.to_string_lossy()
        ));
        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR(params.as_ptr()),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (hinst.0 as isize) <= 32 {
            return Err("未获得管理员权限或用户取消了 UAC 提权请求".into());
        }
        Ok(())
    }

    pub fn query_service_status() -> ServiceStatusSummary {
        let svc_w = encode_w(SERVICE_NAME);
        unsafe {
            let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
                return ServiceStatusSummary {
                    installed: false,
                    running: false,
                    state_text: "无法查询服务状态".into(),
                };
            };
            let svc_res = OpenServiceW(scm, PCWSTR(svc_w.as_ptr()), SERVICE_QUERY_STATUS);
            let Ok(svc) = svc_res else {
                let _ = CloseServiceHandle(scm);
                return ServiceStatusSummary {
                    installed: false,
                    running: false,
                    state_text: "未安装 (用户态运行)".into(),
                };
            };
            let mut st = SERVICE_STATUS::default();
            let ok = QueryServiceStatus(svc, &mut st).is_ok();
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            if !ok {
                return ServiceStatusSummary {
                    installed: true,
                    running: false,
                    state_text: "已安装 (状态未知)".into(),
                };
            }
            let (running, text) = match st.dwCurrentState {
                SERVICE_RUNNING => (true, "已安装 · 运行中 (支持锁屏/UAC)"),
                SERVICE_START_PENDING => (true, "已安装 · 正在启动"),
                SERVICE_STOP_PENDING => (false, "已安装 · 正在停止"),
                SERVICE_STOPPED => (false, "已安装 · 已停止"),
                SERVICE_PAUSED => (false, "已安装 · 已暂停"),
                _ => (false, "已安装"),
            };
            ServiceStatusSummary {
                installed: true,
                running,
                state_text: text.to_owned(),
            }
        }
    }

    fn enable_software_sas_policy() {
        // HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration = 3
        // Enables both Services (1) and Ease-of-Access apps (2) to invoke `SendSAS` (Ctrl+Alt+Del).
        let subkey = encode_w(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
        let val_name = encode_w("SoftwareSASGeneration");
        let mut hkey = HKEY::default();
        unsafe {
            if RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
            .is_ok()
            {
                let v: u32 = 3;
                let _ = RegSetValueExW(
                    hkey,
                    PCWSTR(val_name.as_ptr()),
                    Some(0),
                    REG_DWORD,
                    Some(&v.to_le_bytes()),
                );
                let _ = RegCloseKey(hkey);
            }
        }
    }

    pub fn install_and_start_service(src_data_dir: &Path) -> Result<String, String> {
        let sys_dir = sync_profile_to_system_dir(src_data_dir)?;
        let cur_exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
        let target_exe = sys_dir.join("deskhub-agent.exe");

        // Stop existing service before replacing the binary in ProgramData
        let _ = stop_service();

        let same_file = cur_exe
            .canonicalize()
            .ok()
            .zip(target_exe.canonicalize().ok())
            .is_some_and(|(a, b)| a == b);
        if !same_file {
            std::fs::copy(&cur_exe, &target_exe).map_err(|e| {
                format!(
                    "无法将程序复制到系统目录 {} (请以管理员运行): {e}",
                    target_exe.display()
                )
            })?;
        }

        enable_software_sas_policy();

        let bin_cmd = format!(
            "\"{}\" --service --data-dir \"{}\"",
            target_exe.display(),
            SYSTEM_DATA_DIR
        );
        let svc_w = encode_w(SERVICE_NAME);
        let disp_w = encode_w(SERVICE_DISPLAY_NAME);
        let bin_w = encode_w(&bin_cmd);
        let mut desc_w = encode_w(SERVICE_DESCRIPTION);

        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
                .map_err(|e| format!("打开 Windows 服务管理器失败 (请以管理员运行): {e}"))?;

            // Recreate cleanly if already installed so path/flags are guaranteed up to date
            if let Ok(existing) = OpenServiceW(scm, PCWSTR(svc_w.as_ptr()), SERVICE_ALL_ACCESS) {
                let _ = DeleteService(existing);
                let _ = CloseServiceHandle(existing);
                std::thread::sleep(Duration::from_millis(250));
            }

            let svc = CreateServiceW(
                scm,
                PCWSTR(svc_w.as_ptr()),
                PCWSTR(disp_w.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(bin_w.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(), // LocalSystem
                PCWSTR::null(),
            )
            .map_err(|e| {
                let _ = CloseServiceHandle(scm);
                format!("注册系统服务失败: {e}")
            })?;

            let desc = SERVICE_DESCRIPTIONW {
                lpDescription: PWSTR(desc_w.as_mut_ptr()),
            };
            let _ = ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_DESCRIPTION,
                Some(&desc as *const _ as *const c_void),
            );

            let start_res = StartServiceW(svc, None);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            if let Err(e) = start_res {
                return Err(format!("系统服务已安装，但启动失败: {e}"));
            }
        }

        Ok(format!(
            "DeskHub 系统服务已安装并启动（数据目录: {SYSTEM_DATA_DIR}，支持开机自启/锁屏/UAC）"
        ))
    }

    pub fn uninstall_service() -> Result<String, String> {
        let _ = stop_service();
        let svc_w = encode_w(SERVICE_NAME);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
                .map_err(|e| format!("打开服务管理器失败 (请以管理员运行): {e}"))?;
            let svc = OpenServiceW(scm, PCWSTR(svc_w.as_ptr()), SERVICE_ALL_ACCESS).map_err(|e| {
                let _ = CloseServiceHandle(scm);
                format!("未找到 DeskHub 系统服务: {e}")
            })?;
            let res = DeleteService(svc);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            res.map_err(|e| format!("卸载系统服务失败: {e}"))?;
        }
        Ok("DeskHub 系统服务已停止并卸载".into())
    }

    pub fn start_service() -> Result<String, String> {
        let svc_w = encode_w(SERVICE_NAME);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| format!("打开服务管理器失败: {e}"))?;
            let svc = OpenServiceW(
                scm,
                PCWSTR(svc_w.as_ptr()),
                SERVICE_START | SERVICE_QUERY_STATUS,
            )
            .map_err(|e| {
                let _ = CloseServiceHandle(scm);
                format!("打开服务失败: {e}")
            })?;
            let res = StartServiceW(svc, None);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            res.map_err(|e| format!("启动服务失败: {e}"))?;
        }
        Ok("DeskHub 系统服务已启动".into())
    }

    pub fn stop_service() -> Result<String, String> {
        let svc_w = encode_w(SERVICE_NAME);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| format!("打开服务管理器失败: {e}"))?;
            let Ok(svc) = OpenServiceW(
                scm,
                PCWSTR(svc_w.as_ptr()),
                SERVICE_STOP | SERVICE_QUERY_STATUS,
            ) else {
                let _ = CloseServiceHandle(scm);
                return Ok("服务未安装".into());
            };
            let mut st = SERVICE_STATUS::default();
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if QueryServiceStatus(svc, &mut st).is_ok()
                    && st.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
        }
        Ok("DeskHub 系统服务已停止".into())
    }

    pub fn restart_service() -> Result<String, String> {
        let _ = stop_service();
        std::thread::sleep(Duration::from_millis(250));
        start_service()
    }

    fn report_status(
        state: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE,
        win32_exit: u32,
        wait_hint_ms: u32,
    ) {
        let raw = SVC_STATUS_HANDLE_PTR.load(Ordering::Acquire);
        if raw == 0 {
            return;
        }
        let handle = SERVICE_STATUS_HANDLE(raw as *mut c_void);
        let accepted = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let checkpoint = if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
            0
        } else {
            SVC_STATUS_HANDLE_RAW.fetch_add(1, Ordering::Relaxed) + 1
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: win32_exit,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: checkpoint,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                SVC_STOP_FLAG.store(true, Ordering::Release);
                report_status(SERVICE_STOP_PENDING, 0, 4_000);
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                SVC_SESSION_DIRTY.store(true, Ordering::Release);
                0
            }
            _ => 0,
        }
    }

    fn create_worker_stop_event() -> Option<HANDLE> {
        let name = encode_w(WORKER_STOP_EVENT_NAME);
        unsafe {
            let h = CreateEventW(None, true, false, PCWSTR(name.as_ptr())).ok()?;
            let _ = ResetEvent(h);
            Some(h)
        }
    }

    /// Checks whether the Session-0 service has signaled the active console worker to exit.
    pub fn poll_worker_stop_signal() -> bool {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        let name = encode_w(WORKER_STOP_EVENT_NAME);
        unsafe {
            let Ok(h) = OpenEventW(
                windows::Win32::System::Threading::SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE),
                false,
                PCWSTR(name.as_ptr()),
            ) else {
                return false;
            };
            let signaled = WaitForSingleObject(h, 0) == WAIT_OBJECT_0;
            let _ = CloseHandle(h);
            signaled
        }
    }

    fn spawn_console_system_worker(session_id: u32, data_dir: &Path) -> Option<HANDLE> {
        let exe = std::env::current_exe().ok()?;
        let mut cmd_w = encode_w(&format!(
            "\"{}\" --worker --data-dir \"{}\"",
            exe.display(),
            data_dir.display()
        ));
        let mut desktop_w = encode_w(r"winsta0\default");

        unsafe {
            let mut cur_token = HANDLE::default();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID,
                &mut cur_token,
            )
            .is_err()
            {
                return None;
            }
            let mut dup_token = HANDLE::default();
            const MAXIMUM_ALLOWED_MASK: TOKEN_ACCESS_MASK = TOKEN_ACCESS_MASK(0x0200_0000);
            let dup_res = DuplicateTokenEx(
                cur_token,
                MAXIMUM_ALLOWED_MASK,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut dup_token,
            );
            let _ = CloseHandle(cur_token);
            if dup_res.is_err() {
                return None;
            }

            let sid = session_id;
            if SetTokenInformation(
                dup_token,
                TokenSessionId,
                &sid as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            )
            .is_err()
            {
                let _ = CloseHandle(dup_token);
                return None;
            }

            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let ok = CreateProcessAsUserW(
                Some(dup_token),
                PCWSTR::null(),
                Some(PWSTR(cmd_w.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            )
            .is_ok();
            let _ = CloseHandle(dup_token);
            if !ok {
                return None;
            }
            let _ = CloseHandle(pi.hThread);
            let _ = LocalFree(Some(HLOCAL(std::ptr::null_mut())));
            Some(pi.hProcess)
        }
    }

    fn stop_worker_process(proc_handle: &mut Option<HANDLE>, stop_ev: Option<HANDLE>) {
        if let Some(ev) = stop_ev {
            unsafe {
                let _ = SetEvent(ev);
            }
        }
        if let Some(h) = proc_handle.take() {
            unsafe {
                let waited = WaitForSingleObject(h, 3_000);
                if waited != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(h, 0);
                }
                let _ = CloseHandle(h);
            }
        }
        if let Some(ev) = stop_ev {
            unsafe {
                let _ = ResetEvent(ev);
            }
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let svc_w = encode_w(SERVICE_NAME);
        let Ok(handle) = (unsafe {
            RegisterServiceCtrlHandlerExW(
                PCWSTR(svc_w.as_ptr()),
                Some(service_ctrl_handler),
                None,
            )
        }) else {
            return;
        };
        SVC_STATUS_HANDLE_PTR.store(handle.0 as usize, Ordering::Release);
        report_status(SERVICE_START_PENDING, 0, 3_000);
        SVC_STOP_FLAG.store(false, Ordering::Release);

        let data_dir = SVC_DATA_DIR
            .get()
            .cloned()
            .unwrap_or_else(|| PathBuf::from(SYSTEM_DATA_DIR));
        let stop_ev = create_worker_stop_event();

        report_status(SERVICE_RUNNING, 0, 0);

        let mut worker_handle: Option<HANDLE> = None;
        let mut worker_session: u32 = u32::MAX;

        while !SVC_STOP_FLAG.load(Ordering::Acquire) {
            let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
            let session_changed = SVC_SESSION_DIRTY.swap(false, Ordering::AcqRel);

            let worker_alive = if let Some(h) = worker_handle {
                unsafe { WaitForSingleObject(h, 0) != WAIT_OBJECT_0 }
            } else {
                false
            };

            if !worker_alive && worker_handle.is_some() {
                if let Some(h) = worker_handle.take() {
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                }
                worker_session = u32::MAX;
            }

            if active_sid != u32::MAX {
                let need_respawn = !worker_alive || (session_changed && active_sid != worker_session) || active_sid != worker_session;
                if need_respawn {
                    stop_worker_process(&mut worker_handle, stop_ev);
                    worker_handle = spawn_console_system_worker(active_sid, &data_dir);
                    if worker_handle.is_some() {
                        worker_session = active_sid;
                    }
                }
            }

            std::thread::sleep(Duration::from_millis(600));
        }

        stop_worker_process(&mut worker_handle, stop_ev);
        if let Some(ev) = stop_ev {
            unsafe {
                let _ = CloseHandle(ev);
            }
        }
        report_status(SERVICE_STOPPED, 0, 0);
    }

    pub fn run_windows_service_dispatcher(data_dir: PathBuf) -> Result<(), String> {
        let _ = SVC_DATA_DIR.set(data_dir);
        let mut svc_w = encode_w(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(svc_w.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR::null(),
                lpServiceProc: None,
            },
        ];
        unsafe {
            StartServiceCtrlDispatcherW(table.as_ptr())
                .map_err(|e| format!("StartServiceCtrlDispatcherW 失败 (仅能由 Windows 服务管理器拉起): {e}"))
        }
    }
}

#[cfg(target_os = "windows")]
pub use win::{
    install_and_start_service, is_running_as_admin, poll_worker_stop_signal, query_service_status,
    relaunch_elevated_for_arg, restart_service, run_windows_service_dispatcher, start_service,
    stop_service, uninstall_service,
};

#[cfg(not(target_os = "windows"))]
pub fn is_running_as_admin() -> bool {
    false
}
#[cfg(not(target_os = "windows"))]
pub fn relaunch_elevated_for_arg(_arg: &str, _data_dir: &Path) -> Result<(), String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(target_os = "windows"))]
pub fn query_service_status() -> ServiceStatusSummary {
    ServiceStatusSummary {
        installed: false,
        running: false,
        state_text: "非 Windows 平台".into(),
    }
}
#[cfg(not(target_os = "windows"))]
pub fn install_and_start_service(_src_data_dir: &Path) -> Result<String, String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(target_os = "windows"))]
pub fn uninstall_service() -> Result<String, String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(target_os = "windows"))]
pub fn start_service() -> Result<String, String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(target_os = "windows"))]
pub fn stop_service() -> Result<String, String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(target_os = "windows"))]
pub fn restart_service() -> Result<String, String> {
    Err("仅支持 Windows".into())
}
#[cfg(not(target_os = "windows"))]
pub fn poll_worker_stop_signal() -> bool {
    false
}
#[cfg(not(target_os = "windows"))]
pub fn run_windows_service_dispatcher(_data_dir: PathBuf) -> Result<(), String> {
    Err("仅支持 Windows".into())
}
