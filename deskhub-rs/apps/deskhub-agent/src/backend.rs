//! `DeskHubWindowsBackend` (`kuku_remote::RemoteHostBackend`) and `AgentRuntime`
//! orchestrating LAN TCP/UDP KRP hosting, zero-config LAN discovery, and self-hosted relay standby.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use kuku_proto::{
    AppliedDisplayResolution, CursorShapeKind, CursorShapeSync, DEFAULT_DISCOVERY_UDP_PORT,
    DisplayModesSnapshot, KRP_PROTOCOL_VERSION, KrpInputPacket, LanDiscoveryBeacon, RemoteAppEntry,
    RemoteNodeKind, RemoteTargetSummary, TargetCapabilities, VideoFrameCodec,
};
use kuku_remote::{
    HostClipboardSnapshot, HostIdentityKeypair, PrivateNodeAnnounceMeta, RemoteHostBackend,
    SelfHostedStandbyLiveState, StandbySelfHostedConfig, clear_host_auth_brute_force_lockout,
    detect_local_lan_ips, register_trusted_self_hosted_ws_urls, rotate_host_reconnect_secret_epoch,
    spawn_krp_host_server, spawn_lan_discovery_responder,
    spawn_private_node_standby_worker_with_telemetry,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::watch;

use crate::audio::AudioCaptureHub;
use crate::capture::{CaptureHub, MonitorDescriptor, list_monitors};
use crate::clipboard;
use crate::config::{
    AGENT_VERSION, AgentConfig, load_or_create_identity, load_or_init_config, save_config,
};
use crate::display;
use crate::input::{self, InputInjector};

#[derive(Debug, Clone)]
pub struct ActiveControllerInfo {
    pub session_id: String,
    pub client_name: String,
    pub client_platform: String,
    pub peer_desc: String,
    pub is_relay: bool,
    pub connected_at_ms: u64,
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(target_os = "windows")]
fn update_windows_keep_awake(active: bool) {
    use windows::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    let flags = if active {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe {
        let _ = SetThreadExecutionState(flags);
    }
}

#[cfg(not(target_os = "windows"))]
fn update_windows_keep_awake(_active: bool) {}

pub struct DeskHubWindowsBackend {
    staging_dir: PathBuf,
    config: RwLock<AgentConfig>,
    identity: HostIdentityKeypair,
    identity_fingerprint: String,
    bound_port: AtomicU16,
    capture: Arc<CaptureHub>,
    audio: Arc<AudioCaptureHub>,
    input: InputInjector,
    frame_notify: Arc<tokio::sync::Notify>,
    kick_epoch: AtomicU64,
    kick_notify: tokio::sync::Notify,
    identity_epoch: AtomicU64,
    identity_notify: tokio::sync::Notify,
    active_controllers: Mutex<HashMap<String, ActiveControllerInfo>>,
    session_virtual_displays: Mutex<HashMap<String, Vec<String>>>,
    headless_vdd_attempted: AtomicBool,
}

impl DeskHubWindowsBackend {
    pub fn new(
        data_dir: &Path,
        config: AgentConfig,
        identity: HostIdentityKeypair,
        identity_fingerprint: String,
    ) -> Arc<Self> {
        let staging_dir = data_dir.join("staging");
        let _ = std::fs::create_dir_all(&staging_dir);
        let frame_notify = Arc::new(tokio::sync::Notify::new());
        let capture = CaptureHub::new(Arc::clone(&frame_notify));
        let audio = AudioCaptureHub::new(config.enable_audio, Arc::clone(&frame_notify));
        Arc::new(Self {
            staging_dir,
            config: RwLock::new(config),
            identity,
            identity_fingerprint,
            bound_port: AtomicU16::new(0),
            capture,
            audio,
            input: InputInjector::default(),
            frame_notify,
            kick_epoch: AtomicU64::new(0),
            kick_notify: tokio::sync::Notify::new(),
            identity_epoch: AtomicU64::new(0),
            identity_notify: tokio::sync::Notify::new(),
            active_controllers: Mutex::new(HashMap::new()),
            session_virtual_displays: Mutex::new(HashMap::new()),
            headless_vdd_attempted: AtomicBool::new(false),
        })
    }

    pub fn set_bound_port(&self, port: u16) {
        self.bound_port.store(port, Ordering::Release);
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port.load(Ordering::Acquire)
    }

    pub fn identity_fingerprint(&self) -> &str {
        &self.identity_fingerprint
    }

    pub fn identity_pubkey_hex(&self) -> String {
        self.identity.pubkey_hex()
    }

    pub fn config_snapshot(&self) -> AgentConfig {
        self.config.read().clone()
    }

    pub fn update_config(&self, new_cfg: AgentConfig) {
        let (name_changed, pin_changed, host_id) = {
            let mut g = self.config.write();
            let name_ch = g.device_name != new_cfg.device_name;
            let pin_ch = g.security_pin != new_cfg.security_pin;
            let hid = g.device_id.clone();
            *g = new_cfg.clone();
            (name_ch, pin_ch, hid)
        };
        self.audio.set_enabled(new_cfg.enable_audio);
        if name_changed {
            self.identity_epoch.fetch_add(1, Ordering::AcqRel);
            self.identity_notify.notify_waiters();
        }
        if pin_changed {
            clear_host_auth_brute_force_lockout(&host_id);
            rotate_host_reconnect_secret_epoch();
        }
    }

    pub fn active_controller_count(&self) -> usize {
        self.active_controllers.lock().len()
    }

    pub fn active_controllers_snapshot(&self) -> Vec<ActiveControllerInfo> {
        let mut list: Vec<ActiveControllerInfo> =
            self.active_controllers.lock().values().cloned().collect();
        list.sort_by_key(|c| c.connected_at_ms);
        list
    }

    pub fn kick_all_controllers(&self) {
        rotate_host_reconnect_secret_epoch();
        self.kick_epoch.fetch_add(1, Ordering::AcqRel);
        self.kick_notify.notify_waiters();
        self.input.release_all();
    }

    pub fn shutdown(&self) {
        self.kick_all_controllers();
        self.capture.stop_all();
        self.audio.stop();
        self.input.release_all();
        display::restore_all_temporary_modes();
        update_windows_keep_awake(false);
    }

    fn resolve_monitor(&self, target_id: &str) -> Option<MonitorDescriptor> {
        let monitors = list_monitors();
        monitors
            .iter()
            .find(|m| m.id == target_id)
            .or_else(|| monitors.iter().find(|m| m.is_primary))
            .or_else(|| monitors.first())
            .cloned()
    }

    fn build_target_capabilities(&self, mon: &MonitorDescriptor, total_monitors: u8) -> TargetCapabilities {
        let cfg = self.config.read();
        let mut caps = TargetCapabilities::for_desktop_host(
            RemoteNodeKind::WindowsDesktop,
            total_monitors.max(1),
            mon.refresh_rate.max(60),
        );
        // Prefer H.264 Annex-B + Dual-YUV444 (no HEVC stall on WebView2 controllers).
        caps.media.codecs = vec![
            VideoFrameCodec::H264AnnexB,
            VideoFrameCodec::H264Yuv444Dual,
            VideoFrameCodec::ZlibRgb565,
            VideoFrameCodec::ZlibRgba,
            VideoFrameCodec::RawRgba,
        ];
        caps.media.supports_yuv444 = true;
        caps.media.supports_audio_capture = cfg.enable_audio;
        if let Some(ref mut d) = caps.desktop {
            d.is_virtual = mon.is_virtual;
            d.supports_virtual_display = true;
            d.virtual_display_ready = Some(display::is_vdd_ready());
            d.supports_hide_host_cursor = false;
            d.supports_power_control = false;
            d.supports_uac_elevation = true;
        }
        // Minimal attack surface: pure remote desktop host (no remote PTY / MCP / TCP tunnel).
        caps.terminal = None;
        caps.mcp = None;
        caps.port_mapping = None;
        caps
    }
}

impl RemoteHostBackend for DeskHubWindowsBackend {
    fn host_identity(&self) -> (String, String, String) {
        let cfg = self.config.read();
        (cfg.device_id.clone(), cfg.device_name.clone(), "windows".into())
    }

    fn requires_pin(&self) -> bool {
        true
    }

    fn verify_pin(&self, pin: Option<&str>) -> bool {
        self.config.read().verify_plain_pin(pin)
    }

    fn verify_pin_channel_bound(&self, transcript_id: &[u8; 32], proof: &str) -> Option<bool> {
        Some(self.config.read().verify_channel_bound_pin(transcript_id, proof))
    }

    fn staging_dir(&self) -> PathBuf {
        self.staging_dir.clone()
    }

    fn host_identity_keypair(&self) -> Option<&HostIdentityKeypair> {
        Some(&self.identity)
    }

    fn host_app_version(&self) -> Option<String> {
        Some(format!("DeskHub-Agent/{AGENT_VERSION}"))
    }

    fn is_lan_only_mode(&self) -> bool {
        self.config.read().lan_only_mode
    }

    fn advertised_candidate_addrs(&self) -> Vec<String> {
        let port = self.bound_port();
        if port == 0 {
            return Vec::new();
        }
        detect_local_lan_ips(port)
    }

    fn list_targets(&self) -> Vec<RemoteTargetSummary> {
        let mut monitors = list_monitors();
        if monitors.is_empty()
            && self.config.read().auto_virtual_display_on_headless
            && !self.headless_vdd_attempted.swap(true, Ordering::AcqRel)
            && display::ensure_headless_virtual_display_if_needed()
        {
            monitors = list_monitors();
        }

        if monitors.is_empty() {
            // Expose a placeholder desktop target on headless systems so DeskHub can still attach
            // and invoke "创建虚拟显示器" from the toolbar.
            let dummy = MonitorDescriptor {
                id: "display-1".into(),
                device_name: r"\\.\DISPLAY1".into(),
                friendly_name: "无物理显示器 (可一键创建虚拟屏)".into(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
                refresh_rate: 60,
                is_primary: true,
                is_virtual: false,
            };
            let caps = self.build_target_capabilities(&dummy, 1);
            return vec![RemoteTargetSummary {
                id: dummy.id,
                name: dummy.friendly_name,
                status: "online".into(),
                resolution: (dummy.width, dummy.height),
                refresh_rate: dummy.refresh_rate,
                android_api: None,
                capabilities: caps,
                battery_percent: None,
            }];
        }

        let count = monitors.len().min(16) as u8;
        monitors
            .iter()
            .map(|m| RemoteTargetSummary {
                id: m.id.clone(),
                name: m.friendly_name.clone(),
                status: "online".into(),
                resolution: (m.width, m.height),
                refresh_rate: m.refresh_rate.max(60),
                android_api: None,
                capabilities: self.build_target_capabilities(m, count),
                battery_percent: None,
            })
            .collect()
    }

    fn start_target(&self, _target_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn stop_target(&self, _target_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn clone_target(&self, _target_id: &str, _new_name: Option<&str>) -> Result<String, String> {
        Err("Windows 桌面主机不支持克隆目标".into())
    }

    fn list_apps(&self, _target_id: &str) -> Result<Vec<RemoteAppEntry>, String> {
        Ok(Vec::new())
    }

    fn launch_app(
        &self,
        _target_id: &str,
        _package_name: &str,
        _auto_start: bool,
        _orientation: Option<&str>,
    ) -> Result<String, String> {
        Err("Windows 轻量化被控端未启用远程应用包启动".into())
    }

    fn install_staged_package(
        &self,
        _target_id: &str,
        _package_path: &Path,
        _auto_launch: bool,
    ) -> Result<(Option<String>, String), String> {
        Err("Windows 轻量化被控端不支持 APK 安装".into())
    }

    fn allows_remote_terminal(&self) -> bool {
        false
    }

    fn allows_port_mapping(&self) -> bool {
        false
    }

    fn latest_frame_seq(&self, target_id: &str) -> Option<u32> {
        self.capture.latest_seq(target_id)
    }

    fn latest_rgba_frame(&self, target_id: &str) -> Option<(u32, u32, u32, u16, Arc<Vec<u8>>)> {
        self.capture.latest_rgba_frame(target_id)
    }

    fn set_h264_fps(&self, target_id: &str, fps: u32) {
        self.capture.set_fps(target_id, fps);
    }

    fn set_h264_max_height(&self, target_id: &str, max_height_px: u32) {
        self.capture.set_max_height(target_id, max_height_px);
    }

    fn set_cursor_capture(&self, target_id: &str, capture_cursor: bool) {
        self.capture.set_cursor_capture(target_id, capture_cursor);
    }

    fn wake_capture(&self, target_id: &str, moving_fps: u32) {
        self.capture.wake(target_id, moving_fps);
    }

    fn frame_notify(&self) -> Option<&tokio::sync::Notify> {
        Some(&self.frame_notify)
    }

    fn targets_topology_epoch(&self) -> u64 {
        self.capture.topology_epoch()
    }

    fn host_identity_epoch(&self) -> u64 {
        self.identity_epoch.load(Ordering::Acquire)
    }

    fn host_identity_notify(&self) -> Option<&tokio::sync::Notify> {
        Some(&self.identity_notify)
    }

    fn last_capture_tenths_ms(&self, target_id: &str) -> Option<u16> {
        self.capture.last_capture_tenths_ms(target_id)
    }

    fn capture_rebind_epoch(&self, target_id: &str) -> u32 {
        self.capture.capture_rebind_epoch(target_id)
    }

    fn latest_cursor_shape(&self, target_id: &str) -> Option<CursorShapeSync> {
        if self.capture.is_cursor_captured(target_id) {
            return Some(CursorShapeSync {
                shape: CursorShapeKind::EmbeddedInVideo,
                visible: true,
                hot_x: 0,
                hot_y: 0,
            });
        }
        Some(input::current_cursor_shape())
    }

    fn next_audio_frame(&self, _target_id: &str, after_seq: u32) -> Option<(u32, Arc<Vec<u8>>)> {
        self.audio.next_frame(after_seq)
    }

    fn dispatch_input(&self, target_id: &str, packet: KrpInputPacket) -> Result<(), String> {
        let mon = self.resolve_monitor(target_id);
        self.input.dispatch(mon.as_ref(), packet)
    }

    fn send_key_combo(&self, _target_id: &str, combo: &str) -> Result<String, String> {
        input::send_key_combo(combo)
    }

    fn clipboard_change_seq(&self, _target_id: &str) -> Option<u64> {
        Some(clipboard::clipboard_sequence_number())
    }

    fn get_clipboard(&self, _target_id: &str) -> Result<String, String> {
        clipboard::read_clipboard_text()
    }

    fn set_clipboard(&self, _target_id: &str, text: &str) -> Result<(), String> {
        clipboard::write_clipboard_text(text)
    }

    fn get_clipboard_bundle_full(&self, _target_id: &str) -> Option<HostClipboardSnapshot> {
        clipboard::read_clipboard_snapshot()
    }

    fn set_clipboard_image(&self, _target_id: &str, png_bytes: &[u8]) -> Result<(), String> {
        clipboard::write_clipboard_image_png(png_bytes)
    }

    fn list_display_modes(&self, target_id: &str) -> Result<DisplayModesSnapshot, String> {
        let mon = self
            .resolve_monitor(target_id)
            .ok_or_else(|| "当前无可用显示器".to_owned())?;
        display::list_display_modes(&mon)
    }

    fn set_display_resolution(
        &self,
        target_id: &str,
        width: u32,
        height: u32,
        hi_dpi: Option<bool>,
    ) -> Result<AppliedDisplayResolution, String> {
        self.set_display_resolution_with_options(target_id, width, height, hi_dpi, false, None)
    }

    fn set_display_resolution_with_scope(
        &self,
        target_id: &str,
        width: u32,
        height: u32,
        hi_dpi: Option<bool>,
        permanent: bool,
    ) -> Result<AppliedDisplayResolution, String> {
        self.set_display_resolution_with_options(target_id, width, height, hi_dpi, permanent, None)
    }

    fn set_display_resolution_with_options(
        &self,
        target_id: &str,
        width: u32,
        height: u32,
        hi_dpi: Option<bool>,
        permanent: bool,
        scale_percent: Option<u32>,
    ) -> Result<AppliedDisplayResolution, String> {
        let mon = self
            .resolve_monitor(target_id)
            .ok_or_else(|| "当前无可用显示器".to_owned())?;
        let res = display::set_display_resolution(
            &mon,
            width,
            height,
            hi_dpi,
            permanent,
            scale_percent,
        )?;
        self.capture.bump_topology_epoch();
        Ok(res)
    }

    fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        refresh_rate: u32,
        _hi_dpi: bool,
        _name: Option<&str>,
    ) -> Result<String, String> {
        let id = display::create_virtual_display(width, height, refresh_rate, None)?;
        self.capture.bump_topology_epoch();
        Ok(id)
    }

    fn create_virtual_display_with_scale(
        &self,
        width: u32,
        height: u32,
        refresh_rate: u32,
        _hi_dpi: bool,
        _name: Option<&str>,
        scale_percent: Option<u32>,
    ) -> Result<String, String> {
        let id = display::create_virtual_display(width, height, refresh_rate, scale_percent)?;
        self.capture.bump_topology_epoch();
        Ok(id)
    }

    fn remove_virtual_display(&self, _target_id: &str) -> Result<(), String> {
        display::remove_virtual_display()?;
        self.capture.bump_topology_epoch();
        Ok(())
    }

    fn on_session_virtual_display_created(&self, session_id: &str, target_id: &str) {
        self.session_virtual_displays
            .lock()
            .entry(session_id.to_owned())
            .or_default()
            .push(target_id.to_owned());
    }

    fn on_session_virtual_display_removed(&self, session_id: &str, target_id: &str) {
        let mut map = self.session_virtual_displays.lock();
        if target_id == "all" {
            map.remove(session_id);
        } else if let Some(list) = map.get_mut(session_id) {
            list.retain(|x| x != target_id);
            if list.is_empty() {
                map.remove(session_id);
            }
        }
    }

    fn session_kick_epoch(&self) -> u64 {
        self.kick_epoch.load(Ordering::Acquire)
    }

    fn session_kick_notify(&self) -> Option<&tokio::sync::Notify> {
        Some(&self.kick_notify)
    }

    fn on_controller_connected(
        &self,
        session_id: &str,
        client_name: &str,
        client_platform: &str,
        peer_desc: &str,
        is_relay: bool,
    ) {
        let mut g = self.active_controllers.lock();
        g.insert(
            session_id.to_owned(),
            ActiveControllerInfo {
                session_id: session_id.to_owned(),
                client_name: client_name.to_owned(),
                client_platform: client_platform.to_owned(),
                peer_desc: peer_desc.to_owned(),
                is_relay,
                connected_at_ms: now_epoch_ms(),
            },
        );
        update_windows_keep_awake(true);
        tracing::info!(
            session = %session_id,
            client = %client_name,
            platform = %client_platform,
            relay = is_relay,
            active = g.len(),
            "remote controller connected"
        );
    }

    fn on_controller_disconnected(&self, session_id: &str) {
        let remaining = {
            let mut g = self.active_controllers.lock();
            g.remove(session_id);
            g.len()
        };
        let had_vdd = self
            .session_virtual_displays
            .lock()
            .remove(session_id)
            .is_some_and(|v| !v.is_empty());
        if remaining == 0 {
            self.input.release_all();
            display::restore_all_temporary_modes();
            // Keep virtual display resident on headless machines (0 physical monitors) so
            // DWM/GPU never falls back to black/white screen when the user disconnects;
            // on machines with physical monitors, clean up orphaned session-created VDDs.
            if had_vdd && list_monitors().iter().any(|m| !m.is_virtual) {
                let _ = display::remove_virtual_display();
                self.capture.bump_topology_epoch();
            }
            update_windows_keep_awake(false);
        }
        tracing::info!(
            session = %session_id,
            active = remaining,
            "remote controller disconnected"
        );
    }
}

/// High-level runtime managing the KRP host TCP/UDP listener, optional LAN UDP beacon responder,
/// and optional self-hosted relay standby worker with live hot-reload.
pub struct AgentRuntime {
    handle: tokio::runtime::Handle,
    data_dir: PathBuf,
    backend: Arc<DeskHubWindowsBackend>,
    bound_port: u16,
    enable_discovery_flag: bool,
    server_shutdown_tx: watch::Sender<bool>,
    discovery_shutdown_tx: Mutex<Option<watch::Sender<bool>>>,
    relay_shutdown_tx: Mutex<Option<watch::Sender<bool>>>,
    relay_telemetry: Arc<StdRwLock<SelfHostedStandbyLiveState>>,
}

impl AgentRuntime {
    pub fn start_on(
        handle: tokio::runtime::Handle,
        data_dir: PathBuf,
        bind_host: &str,
        port_override: Option<u16>,
        enable_discovery: bool,
    ) -> Result<Self, String> {
        let mut cfg = load_or_init_config(&data_dir)?;
        if let Some(p) = port_override {
            cfg.listen_port = p;
        }
        kuku_remote::register_runtime_handle(handle.clone());
        let (identity, fp) = load_or_create_identity(&data_dir)?;
        let backend = DeskHubWindowsBackend::new(&data_dir, cfg.clone(), identity, fp);

        let bind_addr = format!("{bind_host}:{}", cfg.listen_port);
        let (server_shutdown_tx, server_shutdown_rx) = watch::channel(false);
        let backend_dyn: Arc<dyn RemoteHostBackend> = backend.clone();
        let bound_port = {
            let _enter = handle.enter();
            spawn_krp_host_server(&bind_addr, backend_dyn, server_shutdown_rx)?
        };
        backend.set_bound_port(bound_port);

        let runtime = Self {
            handle,
            data_dir,
            backend,
            bound_port,
            enable_discovery_flag: enable_discovery,
            server_shutdown_tx,
            discovery_shutdown_tx: Mutex::new(None),
            relay_shutdown_tx: Mutex::new(None),
            relay_telemetry: Arc::new(StdRwLock::new(SelfHostedStandbyLiveState::default())),
        };

        runtime.sync_auxiliary_workers(&cfg);
        tracing::info!(
            bind = %bind_addr,
            port = bound_port,
            peer_code = %cfg.formatted_peer_code(),
            relay_enabled = cfg.has_valid_relay_config(),
            "deskhub-agent runtime started"
        );
        Ok(runtime)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn backend(&self) -> &Arc<DeskHubWindowsBackend> {
        &self.backend
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn config_snapshot(&self) -> AgentConfig {
        self.backend.config_snapshot()
    }

    pub fn relay_state(&self) -> SelfHostedStandbyLiveState {
        self.relay_telemetry
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn local_lan_endpoints(&self) -> Vec<String> {
        let port = self.bound_port;
        let mut addrs: Vec<String> = detect_local_lan_ips(port);
        if addrs.is_empty() {
            addrs.push(format!("127.0.0.1:{port}"));
        }
        addrs
    }

    /// Saves updated config to disk and hot-applies all settings immediately.
    /// Returns `Ok(true)` if `listen_port` changed (requiring a restart to rebind TCP/UDP).
    pub fn apply_config(&self, new_cfg: AgentConfig) -> Result<bool, String> {
        let prev = self.backend.config_snapshot();
        let port_changed = new_cfg.listen_port != prev.listen_port;
        save_config(&self.data_dir, &new_cfg)?;
        self.backend.update_config(new_cfg.clone());
        self.sync_auxiliary_workers(&new_cfg);
        Ok(port_changed)
    }

    fn sync_auxiliary_workers(&self, cfg: &AgentConfig) {
        // 1) LAN Discovery UDP Responder
        if let Some(prev) = self.discovery_shutdown_tx.lock().take() {
            let _ = prev.send(true);
        }
        if self.enable_discovery_flag && cfg.lan_discovery {
            let (disc_tx, disc_rx) = watch::channel(false);
            let backend_ref = Arc::clone(&self.backend);
            let port = self.bound_port;
            let _enter = self.handle.enter();
            spawn_lan_discovery_responder(
                DEFAULT_DISCOVERY_UDP_PORT,
                Arc::new(move || {
                    let c = backend_ref.config_snapshot();
                    let targets = backend_ref.list_targets();
                    let count = targets.len();
                    LanDiscoveryBeacon {
                        protocol_version: KRP_PROTOCOL_VERSION,
                        host_id: c.device_id,
                        host_name: c.device_name,
                        platform: "windows".into(),
                        krp_port: port,
                        requires_pin: true,
                        target_count: count,
                        running_count: count,
                        account_id_hint: None,
                        candidate_addrs: backend_ref.advertised_candidate_addrs(),
                    }
                }),
                disc_rx,
            );
            *self.discovery_shutdown_tx.lock() = Some(disc_tx);
        }

        // 2) Self-Hosted Relay Standby Worker
        if let Some(prev) = self.relay_shutdown_tx.lock().take() {
            let _ = prev.send(true);
        }
        if let Ok(mut t) = self.relay_telemetry.write() {
            *t = SelfHostedStandbyLiveState::default();
        }
        if !cfg.lan_only_mode && cfg.has_valid_relay_config() {
            let ws_url = cfg.relay_ws_url.trim().to_owned();
            register_trusted_self_hosted_ws_urls([ws_url.as_str()]);
            let standby_cfg = StandbySelfHostedConfig {
                ws_url,
                room_id: String::new(),
                access_token: Some(cfg.relay_access_key.trim().to_owned()),
                relay_node_id: None,
                server_pubkey_hex: {
                    let pk = cfg.relay_pubkey_hex.trim();
                    if pk.is_empty() {
                        None
                    } else {
                        Some(pk.to_ascii_lowercase())
                    }
                },
                connection_mode: None,
            };
            let meta = PrivateNodeAnnounceMeta {
                node_kind: RemoteNodeKind::WindowsDesktop,
                apk_flavor: None,
                krp_port: self.bound_port,
            };
            let backend_dyn: Arc<dyn RemoteHostBackend> = self.backend.clone();
            let _enter = self.handle.enter();
            let shut = spawn_private_node_standby_worker_with_telemetry(
                standby_cfg,
                meta,
                backend_dyn,
                Arc::clone(&self.relay_telemetry),
            );
            *self.relay_shutdown_tx.lock() = Some(shut);
        }
    }

    pub fn stop(&self) {
        if let Some(tx) = self.relay_shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        if let Some(tx) = self.discovery_shutdown_tx.lock().take() {
            let _ = tx.send(true);
        }
        let _ = self.server_shutdown_tx.send(true);
        self.backend.shutdown();
    }
}

impl Drop for AgentRuntime {
    fn drop(&mut self) {
        self.stop();
    }
}
