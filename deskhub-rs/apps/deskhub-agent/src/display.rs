//! Windows Display Resolution, CCD DPI Scaling, Automatic Rollback, and Offline Embedded
//! `MttVDD` Virtual Display Manager (resolves headless black/white screen & arbitrary aspect ratio).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use kuku_proto::{AppliedDisplayResolution, DisplayModesSnapshot, DisplayResolutionOption};
use parking_lot::Mutex;

use crate::capture::{MonitorDescriptor, list_monitors};

/// Offline-bundled MIT-licensed, SignPath-signed `Virtual-Display-Driver` (`MttVDD`):
/// - Windows 11 (`build >= 22000`): `26.12.3` (`IddCx 1.11`, ~185 KB)
/// - Windows 10 (`build < 22000`): `24.12.24` (`IddCx 1.10`, ~134 KB)
///
/// Enables offline/intranet virtual display creation on BOTH Windows 10 and Windows 11 hosts!
#[cfg(target_os = "windows")]
const BUNDLED_VDD_WIN11_X64_ZIP: &[u8] = include_bytes!(
    "../../../../reference-projects/kuku-remote/src-tauri/windows/vdd/VirtualDisplayDriver-x64.Driver.Only.zip"
);
#[cfg(target_os = "windows")]
const BUNDLED_VDD_WIN10_X64_ZIP: &[u8] = include_bytes!(
    "../../../../reference-projects/kuku-remote/src-tauri/windows/vdd/VirtualDisplayDriver-x64.Win10.Driver.Only.zip"
);

#[cfg(target_os = "windows")]
const VDD_WIN11_X64_SHA256: &str =
    "9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066";
#[cfg(target_os = "windows")]
const VDD_WIN10_X64_SHA256: &str =
    "f93e7ce3d640c83c419b1b72d2c83b2d8e34d83e8b7ba11f3328a40d2da82fa4";
#[cfg(target_os = "windows")]
const VDD_ROOT_DIR: &str = r"C:\ProgramData\DeskHubAgent\vdd";
#[cfg(target_os = "windows")]
const MTT_VDD_PIPE_PATH: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
#[cfg(target_os = "windows")]
const MTT_VDD_REG_SUBKEY: &str = r"SOFTWARE\MikeTheTech\VirtualDisplayDriver";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VddDriverVariant {
    Win10Legacy2412,
    Win11IddCx111,
}

pub const fn is_windows_10_build(os_build: u32) -> bool {
    os_build > 0 && os_build < 22_000
}

pub const fn select_vdd_driver_variant(os_build: u32) -> VddDriverVariant {
    if is_windows_10_build(os_build) {
        VddDriverVariant::Win10Legacy2412
    } else {
        VddDriverVariant::Win11IddCx111
    }
}

pub const fn should_enable_d3d12_swapchain_for_build(os_build: u32) -> bool {
    os_build == 0 || os_build >= 22_000
}

#[cfg(target_os = "windows")]
pub fn detect_windows_os_build() -> u32 {
    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
    }
    let mut info = RtlOsVersionInfoW {
        dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
        dw_major_version: 0,
        dw_minor_version: 0,
        dw_build_number: 0,
        dw_platform_id: 0,
        sz_csd_version: [0u16; 128],
    };
    let status = unsafe { RtlGetVersion(&mut info) };
    if status == 0 { info.dw_build_number } else { 0 }
}

#[cfg(not(target_os = "windows"))]
pub fn detect_windows_os_build() -> u32 {
    0
}

const DPI_SCALE_STEPS: &[u32] = &[
    100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500,
];

#[derive(Debug, Clone)]
struct SavedDisplayMode {
    width: u32,
    height: u32,
    refresh_rate: u32,
    dpi_scale_percent: Option<u32>,
}

fn saved_modes() -> &'static Mutex<HashMap<String, SavedDisplayMode>> {
    static MAP: OnceLock<Mutex<HashMap<String, SavedDisplayMode>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn vdd_op_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(target_os = "windows")]
fn encode_utf16_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Encodes a NUL-terminated UTF-16LE command for `\\.\pipe\MTTVirtualDisplayPipe`.
pub fn encode_mtt_pipe_command_utf16le(cmd: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((cmd.len() + 1) * 2);
    for u in cmd.encode_utf16() {
        if out.len() + 4 > 254 {
            break;
        }
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

pub fn render_vdd_settings_xml_for_build(
    count: u32,
    custom_modes: &[(u32, u32, u32)],
    os_build: u32,
) -> String {
    let clamped_count = count.clamp(1, 4);
    let variant = select_vdd_driver_variant(os_build);

    // Windows 10 (`MttVDD 24.12.24`): MUST use the native 5-block `<options>` schema with
    // disjoint per-resolution 30Hz + `<global>` rates (0 Cartesian duplicates, <= 55 modes),
    // and MUST NOT include 26.12.3-only `<iddcx>` / `<D3D12SwapChain>` / `<colour>` tags.
    if variant == VddDriverVariant::Win10Legacy2412 {
        const WIN10_MAX_EXPANDED_MODES: usize = 55;
        const WIN10_PER_RES_HZ: u32 = 30;
        let mut global_rates: Vec<u32> = vec![60, 90, 120, 144];
        let mut resolutions: Vec<(u32, u32)> = vec![
            (1280, 720),
            (1366, 768),
            (1600, 900),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
            (2560, 1600),
            (3840, 2160),
        ];
        for &(w, h, hz) in custom_modes.iter().rev() {
            let cw = w.clamp(800, 7680);
            let ch = h.clamp(600, 4320);
            let chz = hz.clamp(24, 240);
            let need_res = !resolutions.contains(&(cw, ch));
            let need_hz = chz != WIN10_PER_RES_HZ && !global_rates.contains(&chz);
            let next_res_len = resolutions.len() + usize::from(need_res);
            let next_rate_len = 1 + global_rates.len() + usize::from(need_hz);
            if next_res_len * next_rate_len <= WIN10_MAX_EXPANDED_MODES {
                if need_res {
                    resolutions.push((cw, ch));
                }
                if need_hz {
                    global_rates.push(chz);
                }
            } else if need_res
                && next_res_len * (1 + global_rates.len()) <= WIN10_MAX_EXPANDED_MODES
            {
                resolutions.push((cw, ch));
            }
        }
        global_rates.sort_unstable();

        let mut global_xml = String::new();
        for r in global_rates {
            global_xml.push_str(&format!("        <g_refresh_rate>{r}</g_refresh_rate>\n"));
        }
        let mut res_xml = String::new();
        for (w, h) in resolutions {
            res_xml.push_str(&format!(
                "        <resolution>\n            <width>{w}</width>\n            <height>{h}</height>\n            <refresh_rate>{WIN10_PER_RES_HZ}</refresh_rate>\n        </resolution>\n"
            ));
        }
        return format!(
            "<?xml version='1.0' encoding='utf-8'?>\n\
<vdd_settings>\n\
    <monitors>\n\
        <count>{clamped_count}</count>\n\
    </monitors>\n\
    <gpu>\n\
        <friendlyname>default</friendlyname>\n\
    </gpu>\n\
    <global>\n\
{global_xml}    </global>\n\
    <resolutions>\n\
{res_xml}    </resolutions>\n\
    <options>\n\
        <CustomEdid>false</CustomEdid>\n\
        <PreventSpoof>false</PreventSpoof>\n\
        <EdidCeaOverride>false</EdidCeaOverride>\n\
        <HardwareCursor>true</HardwareCursor>\n\
        <SDR10bit>false</SDR10bit>\n\
        <HDRPlus>false</HDRPlus>\n\
        <logging>false</logging>\n\
        <debuglogging>false</debuglogging>\n\
    </options>\n\
</vdd_settings>\n"
        );
    }

    // Windows 11 (`MttVDD 26.12.3`, `IddCx 1.11`): full modern schema with `<iddcx><D3D12SwapChain>`.
    let d3d12_swapchain = should_enable_d3d12_swapchain_for_build(os_build);
    let mut rates = vec![30u32, 60, 90, 120, 144];
    let mut modes: Vec<(u32, u32, u32)> = vec![
        (1280, 720, 60),
        (1280, 800, 60),
        (1366, 768, 60),
        (1440, 900, 60),
        (1600, 900, 60),
        (1680, 1050, 60),
        (1920, 1080, 60),
        (1920, 1200, 60),
        (2560, 1440, 60),
        (2560, 1600, 60),
        (3440, 1440, 60),
        (3840, 2160, 60),
    ];
    for &(w, h, hz) in custom_modes {
        let cw = w.clamp(800, 7680);
        let ch = h.clamp(600, 4320);
        let chz = hz.clamp(24, 240);
        if !rates.contains(&chz) {
            rates.push(chz);
        }
        if !modes.contains(&(cw, ch, chz)) {
            modes.push((cw, ch, chz));
        }
    }
    rates.sort_unstable();

    let mut global_xml = String::new();
    for r in rates {
        global_xml.push_str(&format!("        <g_refresh_rate>{r}</g_refresh_rate>\n"));
    }
    let mut res_xml = String::new();
    for (w, h, hz) in modes {
        res_xml.push_str(&format!(
            "        <resolution>\n            <width>{w}</width>\n            <height>{h}</height>\n            <refresh_rate>{hz}</refresh_rate>\n        </resolution>\n"
        ));
    }

    format!(
        "<?xml version='1.0' encoding='utf-8'?>\n\
<vdd_settings>\n\
    <monitors>\n\
        <count>{clamped_count}</count>\n\
    </monitors>\n\
    <gpu>\n\
        <friendlyname>default</friendlyname>\n\
    </gpu>\n\
    <global>\n\
{global_xml}    </global>\n\
    <resolutions>\n\
{res_xml}    </resolutions>\n\
    <logging>\n\
        <SendLogsThroughPipe>false</SendLogsThroughPipe>\n\
        <logging>false</logging>\n\
        <debuglogging>false</debuglogging>\n\
    </logging>\n\
    <colour>\n\
        <SDR10bit>false</SDR10bit>\n\
        <HDRPlus>false</HDRPlus>\n\
        <ColourFormat>RGB</ColourFormat>\n\
    </colour>\n\
    <cursor>\n\
        <HardwareCursor>true</HardwareCursor>\n\
        <CursorMaxX>128</CursorMaxX>\n\
        <CursorMaxY>128</CursorMaxY>\n\
        <AlphaCursorSupport>true</AlphaCursorSupport>\n\
        <XorCursorSupportLevel>2</XorCursorSupportLevel>\n\
    </cursor>\n\
    <edid>\n\
        <CustomEdid>false</CustomEdid>\n\
        <CustomDisplayId>false</CustomDisplayId>\n\
        <PreventSpoof>false</PreventSpoof>\n\
        <EdidCeaOverride>false</EdidCeaOverride>\n\
    </edid>\n\
    <iddcx>\n\
        <D3D12SwapChain>{d3d12_swapchain}</D3D12SwapChain>\n\
        <VirtualI2c>false</VirtualI2c>\n\
        <StaticDesktopReencodeFrameCount>0</StaticDesktopReencodeFrameCount>\n\
    </iddcx>\n\
</vdd_settings>\n"
    )
}

pub fn render_vdd_settings_xml(count: u32, custom_modes: &[(u32, u32, u32)]) -> String {
    render_vdd_settings_xml_for_build(count, custom_modes, detect_windows_os_build())
}

/// Checks whether the MttVDD driver pipe is reachable without pulling extra Win32 feature crates.
#[cfg(target_os = "windows")]
pub fn is_vdd_ready() -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
    }
    let wide = encode_utf16_z(MTT_VDD_PIPE_PATH);
    unsafe { WaitNamedPipeW(wide.as_ptr(), 120) != 0 }
}

#[cfg(not(target_os = "windows"))]
pub fn is_vdd_ready() -> bool {
    false
}

#[cfg(target_os = "windows")]
fn send_mtt_pipe_command(cmd: &str) -> bool {
    use std::ffi::c_void;
    const GENERIC_READ_WRITE: u32 = 0xC000_0000;
    const OPEN_EXISTING: u32 = 3;
    const INVALID_HANDLE: isize = -1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sec: *mut c_void,
            disp: u32,
            flags: u32,
            tmpl: isize,
        ) -> isize;
        fn WriteFile(
            h: isize,
            buf: *const u8,
            len: u32,
            written: *mut u32,
            ov: *mut c_void,
        ) -> i32;
        fn FlushFileBuffers(h: isize) -> i32;
        fn CloseHandle(h: isize) -> i32;
        fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    }

    let wide = encode_utf16_z(MTT_VDD_PIPE_PATH);
    let payload = encode_mtt_pipe_command_utf16le(cmd);
    for _ in 0..8 {
        unsafe {
            let _ = WaitNamedPipeW(wide.as_ptr(), 350);
            let h = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ_WRITE,
                0,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                0,
            );
            if h != INVALID_HANDLE && h != 0 {
                let mut written = 0u32;
                let ok = WriteFile(
                    h,
                    payload.as_ptr(),
                    payload.len() as u32,
                    &mut written,
                    std::ptr::null_mut(),
                ) != 0;
                let _ = FlushFileBuffers(h);
                let _ = CloseHandle(h);
                if ok {
                    return true;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
    false
}

#[cfg(target_os = "windows")]
fn write_vdd_settings_and_registry(count: u32, custom_modes: &[(u32, u32, u32)]) -> Result<std::path::PathBuf, String> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };

    let root = Path::new(VDD_ROOT_DIR);
    std::fs::create_dir_all(root).map_err(|e| format!("创建虚拟屏配置目录失败: {e}"))?;
    let xml = render_vdd_settings_xml(count, custom_modes);
    let xml_path = root.join("vdd_settings.xml");
    std::fs::write(&xml_path, xml).map_err(|e| format!("写入 vdd_settings.xml 失败: {e}"))?;

    // Point MttVDD registry key `VDDPATH` to our folder so MttVDD.dll reads our XML.
    unsafe {
        let subkey = encode_utf16_z(MTT_VDD_REG_SUBKEY);
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR(subkey.as_ptr()),
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .is_ok()
        {
            let val_name = encode_utf16_z("VDDPATH");
            let val_data = encode_utf16_z(VDD_ROOT_DIR);
            let bytes =
                std::slice::from_raw_parts(val_data.as_ptr() as *const u8, val_data.len() * 2);
            let _ = RegSetValueExW(
                hkey,
                windows::core::PCWSTR(val_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(bytes),
            );
            let _ = RegCloseKey(hkey);
        }
    }
    Ok(xml_path)
}

#[cfg(target_os = "windows")]
fn pretrust_vdd_catalog_cert(cat_path: &Path) {
    use std::ffi::c_void;

    const CERT_QUERY_OBJECT_FILE: u32 = 1;
    const CERT_QUERY_CONTENT_FLAG_ALL: u32 = 0x3FFE;
    const CERT_QUERY_FORMAT_FLAG_ALL: u32 = 0x000E;
    const CERT_STORE_PROV_SYSTEM_W: *const u8 = 10 as *const u8;
    const CERT_SYSTEM_STORE_LOCAL_MACHINE: u32 = 0x0002_0000;
    const CERT_STORE_ADD_REPLACE_EXISTING: u32 = 3;
    const CERT_NAME_SIMPLE_DISPLAY_TYPE: u32 = 4;
    const CERT_NAME_ISSUER_FLAG: u32 = 1;

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptQueryObject(
            dw_object_type: u32,
            pv_object: *const c_void,
            dw_expected_content_type_flags: u32,
            dw_expected_format_type_flags: u32,
            dw_flags: u32,
            pdw_msg_and_cert_encoding_type: *mut u32,
            pdw_content_type: *mut u32,
            pdw_format_type: *mut u32,
            ph_cert_store: *mut *mut c_void,
            ph_msg: *mut *mut c_void,
            ppv_context: *mut *const c_void,
        ) -> i32;
        fn CertOpenStore(
            lpsz_store_provider: *const u8,
            dw_encoding_type: u32,
            h_crypt_prov: usize,
            dw_flags: u32,
            pv_para: *const c_void,
        ) -> *mut c_void;
        fn CertEnumCertificatesInStore(
            h_cert_store: *mut c_void,
            p_prev: *const c_void,
        ) -> *const c_void;
        fn CertGetNameStringW(
            p_cert_context: *const c_void,
            dw_type: u32,
            dw_flags: u32,
            pv_type_para: *const c_void,
            psz_name_string: *mut u16,
            cch_name_string: u32,
        ) -> u32;
        fn CertAddCertificateContextToStore(
            h_cert_store: *mut c_void,
            p_cert_context: *const c_void,
            dw_add_disposition: u32,
            pp_store_context: *mut *const c_void,
        ) -> i32;
        fn CertFreeCertificateContext(p_cert_context: *const c_void) -> i32;
        fn CertCloseStore(h_cert_store: *mut c_void, dw_flags: u32) -> i32;
        fn CryptMsgClose(h_crypt_msg: *mut c_void) -> i32;
    }

    let cert_name = |ctx: *const c_void, flags: u32| -> String {
        let mut buf = [0u16; 256];
        let n = unsafe {
            CertGetNameStringW(
                ctx,
                CERT_NAME_SIMPLE_DISPLAY_TYPE,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        };
        if n <= 1 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..(n as usize - 1)])
        }
    };

    let cat_w = encode_utf16_z(&cat_path.to_string_lossy());
    unsafe {
        let mut enc_type = 0u32;
        let mut content_type = 0u32;
        let mut format_type = 0u32;
        let mut h_cat_store: *mut c_void = std::ptr::null_mut();
        let mut h_msg: *mut c_void = std::ptr::null_mut();
        if CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            cat_w.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_ALL,
            CERT_QUERY_FORMAT_FLAG_ALL,
            0,
            &mut enc_type,
            &mut content_type,
            &mut format_type,
            &mut h_cat_store,
            &mut h_msg,
            std::ptr::null_mut(),
        ) == 0
            || h_cat_store.is_null()
        {
            if !h_msg.is_null() {
                let _ = CryptMsgClose(h_msg);
            }
            return;
        }
        let pub_w = encode_utf16_z("TrustedPublisher");
        let ca_w = encode_utf16_z("CA");
        let h_pub = CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE,
            pub_w.as_ptr().cast(),
        );
        let h_ca = CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE,
            ca_w.as_ptr().cast(),
        );
        let mut cur: *const c_void = std::ptr::null();
        loop {
            cur = CertEnumCertificatesInStore(h_cat_store, cur);
            if cur.is_null() {
                break;
            }
            let subj = cert_name(cur, 0);
            let iss = cert_name(cur, CERT_NAME_ISSUER_FLAG);
            if subj.is_empty() || subj.eq_ignore_ascii_case(&iss) {
                continue;
            }
            let low = subj.to_ascii_lowercase();
            let target_store = if low.contains("codesigning ca") || low.contains("code signing ca") {
                h_ca
            } else {
                h_pub
            };
            if !target_store.is_null() {
                let _ = CertAddCertificateContextToStore(
                    target_store,
                    cur,
                    CERT_STORE_ADD_REPLACE_EXISTING,
                    std::ptr::null_mut(),
                );
            }
        }
        if !cur.is_null() {
            let _ = CertFreeCertificateContext(cur);
        }
        if !h_pub.is_null() {
            let _ = CertCloseStore(h_pub, 0);
        }
        if !h_ca.is_null() {
            let _ = CertCloseStore(h_ca, 0);
        }
        let _ = CertCloseStore(h_cat_store, 0);
        if !h_msg.is_null() {
            let _ = CryptMsgClose(h_msg);
        }
    }
}

#[cfg(target_os = "windows")]
fn set_existing_mttvdd_device_state(enable: bool) -> Result<bool, String> {
    use windows::core::GUID;

    const DIGCF_ALLCLASSES: u32 = 0x0000_0004;
    const SPDRP_HARDWAREID: u32 = 0x0000_0001;
    const DIF_PROPERTYCHANGE: u32 = 0x0000_0012;
    const DICS_ENABLE: u32 = 0x0000_0001;
    const DICS_DISABLE: u32 = 0x0000_0002;
    const DICS_FLAG_GLOBAL: u32 = 0x0000_0001;

    #[repr(C)]
    struct SpDevInfoData {
        cb_size: u32,
        class_guid: GUID,
        dev_inst: u32,
        reserved: usize,
    }

    #[repr(C)]
    struct SpClassInstallHeader {
        cb_size: u32,
        install_function: u32,
    }

    #[repr(C)]
    struct SpPropChangeParams {
        header: SpClassInstallHeader,
        state_change: u32,
        scope: u32,
        hw_profile: u32,
    }

    #[link(name = "setupapi")]
    unsafe extern "system" {
        fn SetupDiGetClassDevsW(
            class_guid: *const GUID,
            enumerator: *const u16,
            hwnd: isize,
            flags: u32,
        ) -> isize;
        fn SetupDiEnumDeviceInfo(
            dev_info_set: isize,
            member_index: u32,
            dev_info_data: *mut SpDevInfoData,
        ) -> i32;
        fn SetupDiGetDeviceRegistryPropertyW(
            dev_info_set: isize,
            dev_info_data: *mut SpDevInfoData,
            property: u32,
            property_reg_data_type: *mut u32,
            property_buffer: *mut u8,
            property_buffer_size: u32,
            required_size: *mut u32,
        ) -> i32;
        fn SetupDiSetClassInstallParamsW(
            dev_info_set: isize,
            dev_info_data: *mut SpDevInfoData,
            class_install_params: *const SpClassInstallHeader,
            class_install_params_size: u32,
        ) -> i32;
        fn SetupDiCallClassInstaller(
            install_function: u32,
            dev_info_set: isize,
            dev_info_data: *mut SpDevInfoData,
        ) -> i32;
        fn SetupDiDestroyDeviceInfoList(dev_info_set: isize) -> i32;
    }

    let state_change = if enable { DICS_ENABLE } else { DICS_DISABLE };
    unsafe {
        let hdev = SetupDiGetClassDevsW(std::ptr::null(), std::ptr::null(), 0, DIGCF_ALLCLASSES);
        if hdev == -1 || hdev == 0 {
            return Err("SetupDiGetClassDevsW 失败".into());
        }
        let mut found = false;
        let mut ok_count = 0u32;
        let mut idx = 0u32;
        loop {
            let mut data = SpDevInfoData {
                cb_size: std::mem::size_of::<SpDevInfoData>() as u32,
                class_guid: GUID::zeroed(),
                dev_inst: 0,
                reserved: 0,
            };
            if SetupDiEnumDeviceInfo(hdev, idx, &mut data) == 0 {
                break;
            }
            idx += 1;
            let mut reg_type = 0u32;
            let mut buf = [0u16; 512];
            let mut req_bytes = 0u32;
            if SetupDiGetDeviceRegistryPropertyW(
                hdev,
                &mut data,
                SPDRP_HARDWAREID,
                &mut reg_type,
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut req_bytes,
            ) == 0
            {
                continue;
            }
            let units = ((req_bytes as usize) / 2).min(buf.len());
            let matched = buf[..units].split(|&c| c == 0).any(|part| {
                if part.is_empty() {
                    return false;
                }
                let s = String::from_utf16_lossy(part).to_ascii_lowercase();
                s == r"root\mttvdd" || s == "mttvdd"
            });
            if !matched {
                continue;
            }
            found = true;
            let params = SpPropChangeParams {
                header: SpClassInstallHeader {
                    cb_size: std::mem::size_of::<SpClassInstallHeader>() as u32,
                    install_function: DIF_PROPERTYCHANGE,
                },
                state_change,
                scope: DICS_FLAG_GLOBAL,
                hw_profile: 0,
            };
            if SetupDiSetClassInstallParamsW(
                hdev,
                &mut data,
                &params.header,
                std::mem::size_of::<SpPropChangeParams>() as u32,
            ) != 0
                && SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, hdev, &mut data) != 0
            {
                ok_count += 1;
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(hdev);
        if found && ok_count == 0 {
            return Err("切换 Root\\MttVDD 设备状态失败（需管理员权限或系统服务模式）".into());
        }
        Ok(found)
    }
}

#[cfg(target_os = "windows")]
fn ensure_vdd_driver_installed() -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    if is_vdd_ready() {
        return Ok(());
    }
    // If Root\MttVDD already exists but was previously disabled via DICS_DISABLE, re-enable it
    // cleanly without creating duplicate phantom adapters!
    if matches!(set_existing_mttvdd_device_state(true), Ok(true)) {
        for _ in 0..25 {
            if is_vdd_ready() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
    }

    // Auto-select Win10 (MttVDD 24.12.24 / IddCx 1.10) vs Win11 (MttVDD 26.12.3 / IddCx 1.11)
    let os_build = detect_windows_os_build();
    let variant = select_vdd_driver_variant(os_build);
    let (zip_bytes, expected_sha, driver_subdir) = match variant {
        VddDriverVariant::Win10Legacy2412 => (
            BUNDLED_VDD_WIN10_X64_ZIP,
            VDD_WIN10_X64_SHA256,
            "driver_win10_24_12_24",
        ),
        VddDriverVariant::Win11IddCx111 => (
            BUNDLED_VDD_WIN11_X64_ZIP,
            VDD_WIN11_X64_SHA256,
            "driver_win11_26_12_3",
        ),
    };
    let digest = Sha256::digest(zip_bytes);
    let got_hex = kuku_proto::hex_encode(&digest);
    if got_hex != expected_sha {
        return Err("内置虚拟显示器驱动包校验和异常".into());
    }

    let vdd_dir = Path::new(VDD_ROOT_DIR);
    let driver_dir = vdd_dir.join(driver_subdir);
    std::fs::create_dir_all(&driver_dir).map_err(|e| format!("创建驱动目录失败: {e}"))?;

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| format!("解压内置驱动包失败: {e}"))?;
    let mut inf_path: Option<std::path::PathBuf> = None;
    let mut cat_path: Option<std::path::PathBuf> = None;
    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("读取驱动包条目失败: {e}"))?;
        let Some(rel) = file.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = driver_dir.join(&rel);
        if file.is_dir() {
            let _ = std::fs::create_dir_all(&out_path);
        } else {
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let mut out = std::fs::File::create(&out_path)
                .map_err(|e| format!("写出驱动文件失败: {e}"))?;
            std::io::copy(&mut file, &mut out)
                .map_err(|e| format!("复制驱动文件失败: {e}"))?;
            if let Some(ext) = out_path.extension().and_then(|s| s.to_str()) {
                if ext.eq_ignore_ascii_case("inf") {
                    inf_path = Some(out_path);
                } else if ext.eq_ignore_ascii_case("cat") {
                    cat_path = Some(out_path);
                }
            }
        }
    }
    let inf = inf_path.ok_or_else(|| "内置驱动包中未找到 .inf 安装文件".to_owned())?;
    if let Some(ref cat) = cat_path {
        pretrust_vdd_catalog_cert(cat);
    }

    // Install driver package silently via pnputil (zero console flash)
    let pnp = std::process::Command::new("pnputil.exe")
        .args(["/add-driver", &inf.to_string_lossy(), "/install"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("调用 pnputil 失败（需管理员权限或系统服务模式）: {e}"))?;
    if !pnp.status.success() && !is_vdd_ready() {
        let msg = String::from_utf8_lossy(&pnp.stderr);
        return Err(format!(
            "安装虚拟显示器驱动失败（请以管理员运行或安装 Windows 系统服务）：{}",
            msg.trim()
        ));
    }

    // Create/update Root\MttVDD device node via SetupAPI + newdev.dll
    install_root_mttvdd_device(&inf)?;

    for _ in 0..30 {
        if is_vdd_ready() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    Err("虚拟显示器驱动已注册但管道未就绪，请稍候重试".into())
}

#[cfg(target_os = "windows")]
fn install_root_mttvdd_device(inf_path: &Path) -> Result<(), String> {
    use std::ffi::c_void;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{GUID, PCWSTR, s};

    // GUID_DEVCLASS_DISPLAY = {4d36e968-e325-11ce-bfc1-08002be10318}
    let display_guid = GUID::from_values(
        0x4d36_e968,
        0xe325,
        0x11ce,
        [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
    );

    #[link(name = "setupapi")]
    unsafe extern "system" {
        fn SetupDiCreateDeviceInfoList(class_guid: *const GUID, hwnd: isize) -> isize;
        fn SetupDiCreateDeviceInfoW(
            dev_info_set: isize,
            dev_name: *const u16,
            class_guid: *const GUID,
            desc: *const u16,
            hwnd: isize,
            flags: u32,
            dev_info_data: *mut SpDevInfoData,
        ) -> i32;
        fn SetupDiSetDeviceRegistryPropertyW(
            dev_info_set: isize,
            dev_info_data: *mut SpDevInfoData,
            prop: u32,
            buf: *const u8,
            buf_len: u32,
        ) -> i32;
        fn SetupDiCallClassInstaller(
            func: u32,
            dev_info_set: isize,
            dev_info_data: *mut SpDevInfoData,
        ) -> i32;
        fn SetupDiDestroyDeviceInfoList(dev_info_set: isize) -> i32;
    }

    #[repr(C)]
    struct SpDevInfoData {
        cb_size: u32,
        class_guid: GUID,
        dev_inst: u32,
        reserved: usize,
    }

    let hwid_multi: Vec<u16> = "Root\\MttVDD\0\0".encode_utf16().collect();
    let dev_name = encode_utf16_z("DISPLAY");
    let inf_w = encode_utf16_z(&inf_path.to_string_lossy());
    let hwid_single = encode_utf16_z(r"Root\MttVDD");

    unsafe {
        let hdev = SetupDiCreateDeviceInfoList(&display_guid, 0);
        if hdev == -1 || hdev == 0 {
            return Err("SetupDiCreateDeviceInfoList 失败".into());
        }
        let mut data = SpDevInfoData {
            cb_size: std::mem::size_of::<SpDevInfoData>() as u32,
            class_guid: display_guid,
            dev_inst: 0,
            reserved: 0,
        };
        let created = SetupDiCreateDeviceInfoW(
            hdev,
            dev_name.as_ptr(),
            &display_guid,
            std::ptr::null(),
            0,
            0x01, // DICD_GENERATE_ID
            &mut data,
        ) != 0;
        if created {
            let bytes = std::slice::from_raw_parts(
                hwid_multi.as_ptr() as *const u8,
                hwid_multi.len() * 2,
            );
            let _ = SetupDiSetDeviceRegistryPropertyW(
                hdev,
                &mut data,
                0x0000_0001, // SPDRP_HARDWAREID
                bytes.as_ptr(),
                bytes.len() as u32,
            );
            let _ = SetupDiCallClassInstaller(0x0000_0019, hdev, &mut data); // DIF_REGISTERDEVICE
        }
        let _ = SetupDiDestroyDeviceInfoList(hdev);

        let newdev_w = encode_utf16_z("newdev.dll");
        if let Ok(hmod) = LoadLibraryW(PCWSTR(newdev_w.as_ptr()))
            && let Some(p) = GetProcAddress(hmod, s!("UpdateDriverForPlugAndPlayDevicesW"))
        {
            type UpdateFn = extern "system" fn(isize, *const u16, *const u16, u32, *mut i32) -> i32;
            let update_fn: UpdateFn = std::mem::transmute(p);
            let mut reboot = 0i32;
            let _ = update_fn(
                0,
                hwid_single.as_ptr(),
                inf_w.as_ptr(),
                0x01, // INSTALLFLAG_FORCE
                &mut reboot,
            );
        }
        let _ = std::ptr::null::<c_void>();
    }
    Ok(())
}

/// Lists supported OS resolutions & Windows DPI scale options for `monitor`.
pub fn list_display_modes(mon: &MonitorDescriptor) -> Result<DisplayModesSnapshot, String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Gdi::{DEVMODEW, EnumDisplaySettingsW};
        let dev_w = encode_utf16_z(&mon.device_name);
        let mut uniq: BTreeSet<(u32, u32)> = BTreeSet::new();
        let mut idx = 0u32;
        loop {
            let mut dm = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = unsafe {
                EnumDisplaySettingsW(
                    windows::core::PCWSTR(dev_w.as_ptr()),
                    windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(idx),
                    &mut dm,
                )
                .as_bool()
            };
            if !ok {
                break;
            }
            idx += 1;
            if dm.dmBitsPerPel >= 24 && dm.dmPelsWidth >= 800 && dm.dmPelsHeight >= 600 {
                uniq.insert((dm.dmPelsWidth, dm.dmPelsHeight));
            }
            if idx > 512 {
                break;
            }
        }
        uniq.insert((mon.width, mon.height));
        let max_area = uniq
            .iter()
            .map(|(w, h)| u64::from(*w) * u64::from(*h))
            .max()
            .unwrap_or(0);
        let mut modes: Vec<DisplayResolutionOption> = uniq
            .into_iter()
            .map(|(w, h)| DisplayResolutionOption {
                width: w,
                height: h,
                is_native: u64::from(w) * u64::from(h) == max_area,
                has_hi_dpi: false,
                has_lo_dpi: true,
            })
            .collect();
        modes.sort_by(|a, b| {
            (u64::from(b.width) * u64::from(b.height))
                .cmp(&(u64::from(a.width) * u64::from(a.height)))
        });

        let orig = saved_modes()
            .lock()
            .get(&mon.device_name)
            .map(|s| (s.width, s.height))
            .unwrap_or((mon.width, mon.height));

        let dpi = query_windows_dpi_scale(&mon.device_name);
        let (cur_scale, rec_scale, scale_options) = match dpi {
            Some(info) => (
                Some(info.current_percent),
                Some(info.recommended_percent),
                info.options,
            ),
            None => (None, None, Vec::new()),
        };

        Ok(DisplayModesSnapshot {
            current: (mon.width, mon.height),
            original: orig,
            modes,
            current_hi_dpi: cur_scale.is_some_and(|p| p > 100),
            supports_hi_dpi: !scale_options.is_empty(),
            current_scale_percent: cur_scale,
            recommended_scale_percent: rec_scale,
            scale_options,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(DisplayModesSnapshot {
            current: (mon.width, mon.height),
            original: (mon.width, mon.height),
            modes: vec![DisplayResolutionOption {
                width: mon.width,
                height: mon.height,
                is_native: true,
                has_hi_dpi: false,
                has_lo_dpi: true,
            }],
            current_hi_dpi: false,
            supports_hi_dpi: false,
            current_scale_percent: None,
            recommended_scale_percent: None,
            scale_options: Vec::new(),
        })
    }
}

#[cfg(target_os = "windows")]
fn apply_display_mode_robust(
    device_name: &str,
    w: u32,
    h: u32,
    preferred_hz: Option<u32>,
    permanent: bool,
) -> i32 {
    use windows::Win32::Graphics::Gdi::{
        CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW,
        DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH,
        ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsW,
    };

    let dev_w = encode_utf16_z(device_name);
    let mut matched: Option<DEVMODEW> = None;
    let mut idx = 0u32;
    loop {
        let mut cand = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(
                windows::core::PCWSTR(dev_w.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut cand,
            )
            .as_bool()
        };
        if !ok {
            break;
        }
        idx += 1;
        if cand.dmPelsWidth == w && cand.dmPelsHeight == h && cand.dmBitsPerPel >= 24 {
            let take = match matched {
                None => true,
                Some(ref prev) => {
                    let prev_32 = prev.dmBitsPerPel == 32;
                    let cand_32 = cand.dmBitsPerPel == 32;
                    let prev_pref = preferred_hz.is_some_and(|hz| prev.dmDisplayFrequency == hz);
                    let cand_pref = preferred_hz.is_some_and(|hz| cand.dmDisplayFrequency == hz);
                    (cand_32 && !prev_32)
                        || (cand_32 == prev_32 && cand_pref && !prev_pref)
                        || (cand_32 == prev_32
                            && cand_pref == prev_pref
                            && cand.dmDisplayFrequency > prev.dmDisplayFrequency
                            && cand.dmDisplayFrequency <= 144)
                }
            };
            if take {
                matched = Some(cand);
            }
        }
        if idx > 512 {
            break;
        }
    }

    let mut dm = matched.unwrap_or_else(|| DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        dmPelsWidth: w,
        dmPelsHeight: h,
        dmBitsPerPel: 32,
        dmDisplayFrequency: preferred_hz.unwrap_or(60),
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
        ..Default::default()
    });
    dm.dmPelsWidth = w;
    dm.dmPelsHeight = h;
    dm.dmFields |= DM_PELSWIDTH | DM_PELSHEIGHT;
    if dm.dmBitsPerPel >= 24 {
        dm.dmFields |= DM_BITSPERPEL;
    }
    if dm.dmDisplayFrequency >= 24 {
        dm.dmFields |= DM_DISPLAYFREQUENCY;
    }

    let base_flags = if permanent {
        CDS_UPDATEREGISTRY
    } else {
        CDS_TYPE(0)
    };

    unsafe {
        let staged = ChangeDisplaySettingsExW(
            windows::core::PCWSTR(dev_w.as_ptr()),
            Some(&dm),
            None,
            base_flags | CDS_NORESET,
            None,
        );
        if staged == DISP_CHANGE_SUCCESSFUL {
            let commit = ChangeDisplaySettingsExW(None, None, None, CDS_TYPE(0), None);
            if commit == DISP_CHANGE_SUCCESSFUL {
                return DISP_CHANGE_SUCCESSFUL.0;
            }
        }

        let direct = ChangeDisplaySettingsExW(
            windows::core::PCWSTR(dev_w.as_ptr()),
            Some(&dm),
            None,
            base_flags,
            None,
        );
        if direct == DISP_CHANGE_SUCCESSFUL {
            return DISP_CHANGE_SUCCESSFUL.0;
        }

        let min_dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            dmPelsWidth: w,
            dmPelsHeight: h,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
            ..Default::default()
        };
        ChangeDisplaySettingsExW(
            windows::core::PCWSTR(dev_w.as_ptr()),
            Some(&min_dm),
            None,
            base_flags,
            None,
        )
        .0
    }
}

/// Applies resolution and/or Windows DPI scale to `monitor` (`width == 0 && height == 0` restores original).
pub fn set_display_resolution(
    mon: &MonitorDescriptor,
    width: u32,
    height: u32,
    _hi_dpi: Option<bool>,
    permanent: bool,
    scale_percent: Option<u32>,
) -> Result<AppliedDisplayResolution, String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Gdi::{
            DEVMODEW, DISP_CHANGE_SUCCESSFUL, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW,
        };

        let dev_w = encode_utf16_z(&mon.device_name);

        // (0, 0) => restore saved original mode
        if width == 0 && height == 0 {
            let saved = saved_modes().lock().remove(&mon.device_name);
            if let Some(orig) = saved {
                let rc = apply_display_mode_robust(
                    &mon.device_name,
                    orig.width,
                    orig.height,
                    Some(orig.refresh_rate),
                    false,
                );
                if rc != DISP_CHANGE_SUCCESSFUL.0 {
                    return Err(format!("还原分辨率失败 (DISP_CHANGE={rc})"));
                }
                if let Some(orig_dpi) = orig.dpi_scale_percent {
                    let _ = set_windows_dpi_scale(&mon.device_name, orig_dpi);
                }
                return Ok(AppliedDisplayResolution {
                    logical: (orig.width, orig.height),
                    pixel: (orig.width, orig.height),
                    hi_dpi: orig.dpi_scale_percent.is_some_and(|p| p > 100),
                    scale_percent: orig.dpi_scale_percent,
                });
            }
            return Ok(AppliedDisplayResolution {
                logical: (mon.width, mon.height),
                pixel: (mon.width, mon.height),
                hi_dpi: false,
                scale_percent: query_windows_dpi_scale(&mon.device_name).map(|d| d.current_percent),
            });
        }

        // Record original mode before first non-permanent override
        if !permanent {
            let mut map = saved_modes().lock();
            map.entry(mon.device_name.clone()).or_insert_with(|| {
                let mut cur_dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let _ = unsafe {
                    EnumDisplaySettingsW(
                        windows::core::PCWSTR(dev_w.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut cur_dm,
                    )
                };
                SavedDisplayMode {
                    width: if cur_dm.dmPelsWidth > 0 {
                        cur_dm.dmPelsWidth
                    } else {
                        mon.width
                    },
                    height: if cur_dm.dmPelsHeight > 0 {
                        cur_dm.dmPelsHeight
                    } else {
                        mon.height
                    },
                    refresh_rate: cur_dm.dmDisplayFrequency.max(60),
                    dpi_scale_percent: query_windows_dpi_scale(&mon.device_name)
                        .map(|d| d.current_percent),
                }
            });
        } else {
            saved_modes().lock().remove(&mon.device_name);
        }

        let target_w = (width.clamp(800, 7680)) & !1;
        let target_h = (height.clamp(600, 4320)) & !1;

        let mut rc = apply_display_mode_robust(&mon.device_name, target_w, target_h, None, permanent);
        // If target is an MttVDD virtual display and mode wasn't pre-listed, inject custom mode & RELOAD_DRIVER!
        if rc != DISP_CHANGE_SUCCESSFUL.0 && mon.is_virtual && is_vdd_ready() {
            let _guard = vdd_op_lock().lock();
            if write_vdd_settings_and_registry(1, &[(target_w, target_h, mon.refresh_rate.max(60))])
                .is_ok()
                && send_mtt_pipe_command("RELOAD_DRIVER")
            {
                std::thread::sleep(std::time::Duration::from_millis(450));
                rc = apply_display_mode_robust(&mon.device_name, target_w, target_h, None, permanent);
            }
        }
        if rc != DISP_CHANGE_SUCCESSFUL.0 {
            return Err(format!("显示器不支持 {target_w}×{target_h} (code={rc})"));
        }

        let mut applied_scale = query_windows_dpi_scale(&mon.device_name).map(|d| d.current_percent);
        if let Some(pct) = scale_percent
            && set_windows_dpi_scale(&mon.device_name, pct).is_ok()
        {
            applied_scale = Some(pct);
        }

        Ok(AppliedDisplayResolution {
            logical: (target_w, target_h),
            pixel: (target_w, target_h),
            hi_dpi: applied_scale.is_some_and(|p| p > 100),
            scale_percent: applied_scale,
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (mon, width, height, _hi_dpi, permanent, scale_percent);
        Err("仅支持 Windows 平台".into())
    }
}

pub fn restore_all_temporary_modes() {
    let entries: Vec<(String, SavedDisplayMode)> = saved_modes().lock().drain().collect();
    if entries.is_empty() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        for (dev_name, orig) in entries {
            let _ = apply_display_mode_robust(
                &dev_name,
                orig.width,
                orig.height,
                Some(orig.refresh_rate),
                false,
            );
            if let Some(dpi) = orig.dpi_scale_percent {
                let _ = set_windows_dpi_scale(&dev_name, dpi);
            }
        }
    }
}

/// Creates a dynamic virtual display via embedded `MttVDD` driver (`width×height@refresh_rate`).
pub fn create_virtual_display(
    width: u32,
    height: u32,
    refresh_rate: u32,
    scale_percent: Option<u32>,
) -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        let _lock = vdd_op_lock().lock();
        let w = (width.clamp(800, 7680)) & !1;
        let h = (height.clamp(600, 4320)) & !1;
        let hz = refresh_rate.clamp(30, 144);

        let before: BTreeSet<String> = list_monitors()
            .into_iter()
            .map(|m| m.device_name)
            .collect();

        write_vdd_settings_and_registry(1, &[(w, h, hz)])?;
        ensure_vdd_driver_installed()?;
        let _ = send_mtt_pipe_command("RELOAD_DRIVER");
        std::thread::sleep(std::time::Duration::from_millis(160));
        let _ = send_mtt_pipe_command("SETDISPLAYCOUNT 1");

        // Ensure Windows extends desktop onto newly attached virtual output
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetDisplayConfig(
                n_paths: u32,
                paths: *const std::ffi::c_void,
                n_modes: u32,
                modes: *const std::ffi::c_void,
                flags: u32,
            ) -> i32;
        }
        unsafe {
            // SDC_APPLY (0x80) | SDC_TOPOLOGY_EXTEND (0x04) | SDC_ALLOW_CHANGES (0x400)
            let _ = SetDisplayConfig(0, std::ptr::null(), 0, std::ptr::null(), 0x484);
        }

        let mut found_mon: Option<MonitorDescriptor> = None;
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(160));
            let now = list_monitors();
            if let Some(m) = now
                .iter()
                .find(|m| m.is_virtual && !before.contains(&m.device_name))
                .or_else(|| now.iter().find(|m| m.is_virtual))
            {
                found_mon = Some(m.clone());
                break;
            }
        }
        let Some(mon) = found_mon else {
            return Err("虚拟显示器已触发创建，但 Windows 暂未上报新屏幕（请确认已安装服务或以管理员运行）".into());
        };
        for _ in 0..4 {
            if set_display_resolution(&mon, w, h, None, true, scale_percent).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        Ok(mon.id)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (width, height, refresh_rate, scale_percent);
        Err("虚拟显示器仅支持 Windows".into())
    }
}

/// Removes active `MttVDD` virtual displays by disabling `Root\MttVDD` (`DICS_DISABLE`),
/// cleanly unplugging the virtual display without uninstalling the driver.
pub fn remove_virtual_display() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let _lock = vdd_op_lock().lock();
        match set_existing_mttvdd_device_state(false) {
            Ok(true) => {
                for _ in 0..20 {
                    if !is_vdd_ready() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// If a headless Windows machine has zero active monitors, attempts to attach a 1920×1080 virtual display.
pub fn ensure_headless_virtual_display_if_needed() -> bool {
    if !list_monitors().is_empty() {
        return false;
    }
    create_virtual_display(1920, 1080, 60, Some(100)).is_ok()
}

// ---------------------------------------------------------------------------
// Windows CCD (Connecting & Configuring Displays) DPI Scale Query/Setter
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
struct WinDpiScaleInfo {
    adapter_id_low: u32,
    adapter_id_high: i32,
    source_id: u32,
    min_rel: i32,
    max_rel: i32,
    current_percent: u32,
    recommended_percent: u32,
    options: Vec<u32>,
}

#[cfg(target_os = "windows")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LuidRaw {
    low: u32,
    high: i32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
#[derive(Clone, Copy)]
struct DisplayConfigHeader {
    req_type: i32,
    size: u32,
    adapter_id: LuidRaw,
    id: u32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct DisplayConfigSourceDeviceName {
    header: DisplayConfigHeader,
    view_gdi_device_name: [u16; 32],
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct DisplayConfigGetDpiScale {
    header: DisplayConfigHeader,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct DisplayConfigSetDpiScale {
    header: DisplayConfigHeader,
    scale_rel: i32,
}

#[cfg(target_os = "windows")]
fn query_windows_dpi_scale(gdi_device_name: &str) -> Option<WinDpiScaleInfo> {
    use std::ffi::c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDisplayConfigBufferSizes(flags: u32, num_paths: *mut u32, num_modes: *mut u32) -> i32;
        fn QueryDisplayConfig(
            flags: u32,
            num_paths: *mut u32,
            paths: *mut u8,
            num_modes: *mut u32,
            modes: *mut u8,
            cur_topo: *mut c_void,
        ) -> i32;
        fn DisplayConfigGetDeviceInfo(packet: *mut c_void) -> i32;
    }

    const QDC_ONLY_ACTIVE_PATHS: u32 = 2;
    const PATH_INFO_SIZE: usize = 72; // sizeof(DISPLAYCONFIG_PATH_INFO) on x64
    const MODE_INFO_SIZE: usize = 64; // sizeof(DISPLAYCONFIG_MODE_INFO) on x64
    const GET_SOURCE_NAME: i32 = 1;
    const GET_DPI_SCALE: i32 = -3;

    unsafe {
        let mut num_paths = 0u32;
        let mut num_modes = 0u32;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes) != 0
            || num_paths == 0
        {
            return None;
        }
        let mut paths = vec![0u8; (num_paths as usize) * PATH_INFO_SIZE];
        let mut modes = vec![0u8; (num_modes as usize) * MODE_INFO_SIZE];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        ) != 0
        {
            return None;
        }

        for i in 0..(num_paths as usize) {
            let base = i * PATH_INFO_SIZE;
            // DISPLAYCONFIG_PATH_SOURCE_INFO starts at offset 0: adapterId (LUID: u32, i32), id (u32)
            let adapter_low = u32::from_ne_bytes(paths[base..base + 4].try_into().ok()?);
            let adapter_high = i32::from_ne_bytes(paths[base + 4..base + 8].try_into().ok()?);
            let source_id = u32::from_ne_bytes(paths[base + 8..base + 12].try_into().ok()?);

            let mut src_name = DisplayConfigSourceDeviceName {
                header: DisplayConfigHeader {
                    req_type: GET_SOURCE_NAME,
                    size: std::mem::size_of::<DisplayConfigSourceDeviceName>() as u32,
                    adapter_id: LuidRaw {
                        low: adapter_low,
                        high: adapter_high,
                    },
                    id: source_id,
                },
                view_gdi_device_name: [0u16; 32],
            };
            if DisplayConfigGetDeviceInfo(&mut src_name as *mut _ as *mut c_void) != 0 {
                continue;
            }
            let len = src_name
                .view_gdi_device_name
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(32);
            let name = String::from_utf16_lossy(&src_name.view_gdi_device_name[..len]);
            if !name.eq_ignore_ascii_case(gdi_device_name) {
                continue;
            }

            let mut dpi_req = DisplayConfigGetDpiScale {
                header: DisplayConfigHeader {
                    req_type: GET_DPI_SCALE,
                    size: std::mem::size_of::<DisplayConfigGetDpiScale>() as u32,
                    adapter_id: LuidRaw {
                        low: adapter_low,
                        high: adapter_high,
                    },
                    id: source_id,
                },
                min_scale_rel: 0,
                cur_scale_rel: 0,
                max_scale_rel: 0,
            };
            if DisplayConfigGetDeviceInfo(&mut dpi_req as *mut _ as *mut c_void) != 0 {
                return None;
            }
            // min_scale_rel is the negative offset from recommended scale to 100% (index 0)
            let rec_idx = (-dpi_req.min_scale_rel).clamp(0, (DPI_SCALE_STEPS.len() - 1) as i32) as usize;
            let cur_idx = (rec_idx as i32 + dpi_req.cur_scale_rel)
                .clamp(0, (DPI_SCALE_STEPS.len() - 1) as i32) as usize;
            let max_idx = (rec_idx as i32 + dpi_req.max_scale_rel)
                .clamp(0, (DPI_SCALE_STEPS.len() - 1) as i32) as usize;
            let options: Vec<u32> = DPI_SCALE_STEPS[..=max_idx]
                .iter()
                .copied()
                .filter(|&p| p <= 250)
                .collect();
            return Some(WinDpiScaleInfo {
                adapter_id_low: adapter_low,
                adapter_id_high: adapter_high,
                source_id,
                min_rel: dpi_req.min_scale_rel,
                max_rel: dpi_req.max_scale_rel,
                current_percent: DPI_SCALE_STEPS[cur_idx],
                recommended_percent: DPI_SCALE_STEPS[rec_idx],
                options,
            });
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn set_windows_dpi_scale(gdi_device_name: &str, target_percent: u32) -> Result<(), String> {
    use std::ffi::c_void;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn DisplayConfigSetDeviceInfo(packet: *const c_void) -> i32;
    }

    const SET_DPI_SCALE: i32 = -4;
    let info = query_windows_dpi_scale(gdi_device_name)
        .ok_or_else(|| "无法读取该显示器的 Windows DPI 缩放配置".to_owned())?;
    let target_idx = DPI_SCALE_STEPS
        .iter()
        .enumerate()
        .min_by_key(|&(_, &p)| p.abs_diff(target_percent))
        .map(|(i, _)| i as i32)
        .unwrap_or(0);
    let rec_idx = -info.min_rel;
    let desired_rel = (target_idx - rec_idx).clamp(info.min_rel, info.max_rel);

    let req = DisplayConfigSetDpiScale {
        header: DisplayConfigHeader {
            req_type: SET_DPI_SCALE,
            size: std::mem::size_of::<DisplayConfigSetDpiScale>() as u32,
            adapter_id: LuidRaw {
                low: info.adapter_id_low,
                high: info.adapter_id_high,
            },
            id: info.source_id,
        },
        scale_rel: desired_rel,
    };
    let rc = unsafe { DisplayConfigSetDeviceInfo(&req as *const _ as *const c_void) };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!("设置 Windows DPI 缩放失败 (code={rc})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vdd_xml_and_pipe_command_format_cleanly() {
        assert_eq!(select_vdd_driver_variant(19045), VddDriverVariant::Win10Legacy2412);
        assert_eq!(select_vdd_driver_variant(22631), VddDriverVariant::Win11IddCx111);

        let xml_w11 = render_vdd_settings_xml_for_build(1, &[(2560, 1440, 120)], 22631);
        assert!(xml_w11.contains("<count>1</count>"));
        assert!(xml_w11.contains("<g_refresh_rate>120</g_refresh_rate>"));
        assert!(xml_w11.contains("<width>2560</width>"));
        assert!(xml_w11.contains("<iddcx>"));
        assert!(xml_w11.contains("<D3D12SwapChain>true</D3D12SwapChain>"));
        assert!(xml_w11.contains("<HardwareCursor>true</HardwareCursor>"));

        let xml_w10 = render_vdd_settings_xml_for_build(1, &[(1920, 1080, 60)], 19045);
        assert!(xml_w10.contains("<options>"));
        assert!(xml_w10.contains("<refresh_rate>30</refresh_rate>"));
        assert!(!xml_w10.contains("<iddcx>"));
        assert!(!xml_w10.contains("<D3D12SwapChain>"));
        assert!(!xml_w10.contains("<colour>"));

        let cmd = encode_mtt_pipe_command_utf16le("RELOAD_DRIVER");
        assert_eq!(cmd.len(), ("RELOAD_DRIVER".len() + 1) * 2);
        assert_eq!(&cmd[cmd.len() - 2..], &[0, 0]);
    }
}
