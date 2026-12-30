//! 真实本地环回 SSH + SFTP 服务器端到端验证测试：
//! 覆盖 TCP 握手、Ed25519 主机密钥确认/拒绝（红线 #15）、密码认证、PTY 交互与跨包中文 UTF-8、
//! OSC 7 / OSC 1337 工作目录追踪、独立 exec 通道、以及同连接复用的 SFTP 完整文件操作闭环。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use deskhub_domain::RemoteSessionState;
use deskhub_ssh::{HostKeyVerifyInfo, SshConnectRequest, TerminalSink, spawn_ssh_session};
use russh::keys::{Algorithm, PrivateKey, ssh_key::rand_core::OsRng};
use russh::server::{Auth, Msg, Server as _, Session};
use russh::{Channel, ChannelId, CryptoVec, Pty};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;

// =========================================================================
// 轻量级内存/磁盘真 SFTP 服务端处理器
// =========================================================================

struct LocalFsSftpHandler {
    root: PathBuf,
    next_id: u64,
    dir_handles: HashMap<String, (PathBuf, bool)>,
    file_handles: HashMap<String, PathBuf>,
    custom_modes: HashMap<PathBuf, u32>,
}

impl LocalFsSftpHandler {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            next_id: 1,
            dir_handles: HashMap::new(),
            file_handles: HashMap::new(),
            custom_modes: HashMap::new(),
        }
    }

    fn alloc_handle(&mut self) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("h{id}")
    }

    fn resolve(&self, raw: &str) -> PathBuf {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
            return self.root.clone();
        }
        let stripped = trimmed.trim_start_matches('/');
        if stripped.is_empty() {
            return self.root.clone();
        }
        let mut p = self.root.clone();
        for comp in stripped.split('/') {
            if !comp.is_empty() && comp != "." && comp != ".." {
                p.push(comp);
            }
        }
        p
    }

    fn to_virtual(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) => {
                let s = rel.to_string_lossy().replace('\\', "/");
                if s.is_empty() {
                    "/".to_string()
                } else {
                    format!("/{s}")
                }
            }
            Err(_) => "/".to_string(),
        }
    }

    fn attrs_for(&self, path: &Path) -> Result<FileAttributes, StatusCode> {
        let meta = std::fs::metadata(path).map_err(|_| StatusCode::NoSuchFile)?;
        let mut attrs = FileAttributes::empty();
        attrs.size = Some(meta.len());
        let is_dir = meta.is_dir();
        let mode = self
            .custom_modes
            .get(path)
            .copied()
            .unwrap_or(if is_dir { 0o755 } else { 0o644 });
        let type_bits = if is_dir { 0o040000 } else { 0o100000 };
        attrs.permissions = Some(type_bits | (mode & 0o7777));
        attrs.mtime = Some(1_700_000_000);
        Ok(attrs)
    }

    fn ok_status(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        }
    }
}

impl russh_sftp::server::Handler for LocalFsSftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let p = self.resolve(&path.to_string());
        let virt = self.to_virtual(&p);
        Ok(Name {
            id,
            files: vec![File::dummy(virt)],
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let p = self.resolve(&path.to_string());
        if !p.is_dir() {
            return Err(StatusCode::NoSuchFile);
        }
        let h = self.alloc_handle();
        self.dir_handles.insert(h.clone(), (p, false));
        Ok(Handle {
            id,
            handle: SftpHandle::from(h),
        })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        let Some((dir, done)) = self.dir_handles.get_mut(&key) else {
            return Err(StatusCode::Failure);
        };
        if *done {
            return Err(StatusCode::Eof);
        }
        *done = true;
        let dir_path = dir.clone();
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir_path).map_err(|_| StatusCode::Failure)? {
            let entry = entry.map_err(|_| StatusCode::Failure)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let attrs = self.attrs_for(&entry.path())?;
            files.push(File::new(name, attrs));
        }
        Ok(Name { id, files })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let p = self.resolve(&filename.to_string());
        if pflags.contains(OpenFlags::CREATE) || pflags.contains(OpenFlags::TRUNCATE) {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&p, b"").map_err(|_| StatusCode::Failure)?;
        } else if !p.exists() {
            return Err(StatusCode::NoSuchFile);
        }
        let h = self.alloc_handle();
        self.file_handles.insert(h.clone(), p);
        Ok(Handle {
            id,
            handle: SftpHandle::from(h),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        use std::io::{Seek, SeekFrom, Write};
        let path = self
            .file_handles
            .get(std::str::from_utf8(handle.as_bytes()).unwrap_or(""))
            .ok_or(StatusCode::Failure)?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|_| StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        f.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        use std::io::{Read, Seek, SeekFrom};
        let path = self
            .file_handles
            .get(std::str::from_utf8(handle.as_bytes()).unwrap_or(""))
            .ok_or(StatusCode::Failure)?;
        let mut f = std::fs::File::open(path).map_err(|_| StatusCode::NoSuchFile)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = f.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let key = String::from_utf8_lossy(handle.as_bytes()).into_owned();
        self.dir_handles.remove(&key);
        self.file_handles.remove(&key);
        Ok(Self::ok_status(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let p = self.resolve(&path.to_string());
        Ok(Attrs {
            id,
            attrs: self.attrs_for(&p)?,
        })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        self.stat(id, path).await
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let path = self
            .file_handles
            .get(std::str::from_utf8(handle.as_bytes()).unwrap_or(""))
            .ok_or(StatusCode::Failure)?
            .clone();
        Ok(Attrs {
            id,
            attrs: self.attrs_for(&path)?,
        })
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let p = self.resolve(&path.to_string());
        std::fs::create_dir_all(&p).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        let p = self.resolve(&path.to_string());
        std::fs::remove_dir(&p).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let p = self.resolve(&filename.to_string());
        std::fs::remove_file(&p).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let old = self.resolve(&oldpath.to_string());
        let new = self.resolve(&newpath.to_string());
        std::fs::rename(&old, &new).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: SftpString,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let p = self.resolve(&path.to_string());
        if let Some(perms) = attrs.permissions {
            self.custom_modes.insert(p, perms & 0o7777);
        }
        Ok(Self::ok_status(id))
    }
}

// =========================================================================
// 轻量级真 russh 服务端（支持密码登录、PTY 回显、跨包中文、OSC7/1337、exec、SFTP）
// =========================================================================

#[derive(Clone)]
struct TestSshServer {
    sftp_root: PathBuf,
}

struct TestSshHandler {
    sftp_root: PathBuf,
    channels: HashMap<ChannelId, Channel<Msg>>,
    pty_channel: Option<ChannelId>,
}

impl russh::server::Server for TestSshServer {
    type Handler = TestSshHandler;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        TestSshHandler {
            sftp_root: self.sftp_root.clone(),
            channels: HashMap::new(),
            pty_channel: None,
        }
    }
}

impl russh::server::Handler for TestSshHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "ops" && password == "Secret#2026" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        self.channels.insert(channel.id(), channel);
        Ok(true)
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.pty_channel = Some(channel);
        session.channel_success(channel)?;
        // 故意拆分一个 3 字节中文字符 "稳" (E7 A8 B3) 在两个 TCP 包中发送，验证跨包 UTF-8 流解码器！
        let prefix = b"Welcome DeskHub ";
        let mut first_pkt = Vec::from(&prefix[..]);
        first_pkt.push(0xE7);
        first_pkt.push(0xA8);
        session.data(channel, CryptoVec::from_slice(&first_pkt))?;
        let mut second_pkt = vec![0xB3];
        second_pkt.extend_from_slice(b" \x1b]7;file://testbox/var/log\x07$ ");
        session.data(channel, CryptoVec::from_slice(&second_pkt))?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.pty_channel != Some(channel) {
            return Ok(());
        }
        let text = String::from_utf8_lossy(data);
        if text.contains("cd_iterm") {
            session.data(
                channel,
                CryptoVec::from_slice(b"\x1b]1337;CurrentDir=/etc/nginx\x07OK_ITERM\r\n"),
            )?;
        } else {
            let echo = format!("ECHO:{text}");
            session.data(channel, CryptoVec::from_slice(echo.as_bytes()))?;
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let cmd = String::from_utf8_lossy(data);
        if cmd.contains("uname") {
            session.data(channel, CryptoVec::from_slice(b"Linux testbox 6.8.0\n"))?;
            session.exit_status_request(channel, 0)?;
        } else if cmd.contains("fail_cmd") {
            session.extended_data(channel, 1, CryptoVec::from_slice(b"boom stderr\n"))?;
            session.exit_status_request(channel, 42)?;
        } else {
            // 忽略后台资源监控探针命令的复杂脚本，返回空以防阻塞
            session.exit_status_request(channel, 0)?;
        }
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp"
            && let Some(ch) = self.channels.remove(&channel)
        {
            session.channel_success(channel)?;
            let handler = LocalFsSftpHandler::new(self.sftp_root.clone());
            tokio::spawn(async move {
                russh_sftp::server::run(ch.into_stream(), handler).await;
            });
            return Ok(());
        }
        session.channel_failure(channel)?;
        Ok(())
    }
}

// =========================================================================
// 测试用 TerminalSink
// =========================================================================

struct RecordingSink {
    accept_host_key: bool,
    verified_keys: Mutex<Vec<HostKeyVerifyInfo>>,
    states: Mutex<Vec<RemoteSessionState>>,
    stdout: Mutex<String>,
    cwds: Mutex<Vec<String>>,
    connected_notify: Notify,
    failed_notify: Notify,
    output_notify: Notify,
}

impl RecordingSink {
    fn new(accept_host_key: bool) -> Arc<Self> {
        Arc::new(Self {
            accept_host_key,
            verified_keys: Mutex::new(Vec::new()),
            states: Mutex::new(Vec::new()),
            stdout: Mutex::new(String::new()),
            cwds: Mutex::new(Vec::new()),
            connected_notify: Notify::new(),
            failed_notify: Notify::new(),
            output_notify: Notify::new(),
        })
    }
}

impl TerminalSink for RecordingSink {
    fn on_state(&self, _session_id: Uuid, state: RemoteSessionState, _error: Option<String>) {
        self.states.lock().unwrap().push(state);
        if state == RemoteSessionState::Connected {
            self.connected_notify.notify_waiters();
        } else if state == RemoteSessionState::Failed {
            self.failed_notify.notify_waiters();
        }
    }

    fn on_stdout(&self, _session_id: Uuid, data: Bytes) {
        self.stdout
            .lock()
            .unwrap()
            .push_str(&String::from_utf8_lossy(&data));
        self.output_notify.notify_waiters();
    }

    fn verify_host_key(&self, _session_id: Uuid, info: HostKeyVerifyInfo) -> oneshot::Receiver<bool> {
        self.verified_keys.lock().unwrap().push(info);
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(self.accept_host_key);
        rx
    }

    fn on_cwd_changed(&self, _session_id: Uuid, cwd: String) {
        self.cwds.lock().unwrap().push(cwd);
        self.output_notify.notify_waiters();
    }
}

async fn start_loopback_ssh_server(sftp_root: PathBuf) -> u16 {
    let key = PrivateKey::random(&mut OsRng, Algorithm::Ed25519).unwrap();
    let cfg = Arc::new(russh::server::Config {
        keys: vec![key],
        auth_rejection_time: Duration::from_millis(20),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut srv = TestSshServer { sftp_root };
    tokio::spawn(async move {
        let _ = srv.run_on_socket(cfg, &listener).await;
    });
    port
}

#[tokio::test]
async fn real_loopback_ssh_pty_utf8_osc_exec_and_sftp_end_to_end() {
    let temp_dir = std::env::temp_dir().join(format!("deskhub-ssh-e2e-{}", Uuid::new_v4()));
    let remote_root = temp_dir.join("remote_root");
    let local_dir = temp_dir.join("local");
    std::fs::create_dir_all(&remote_root).unwrap();
    std::fs::create_dir_all(&local_dir).unwrap();

    let port = start_loopback_ssh_server(remote_root.clone()).await;

    // 1. 红线 #15：拒绝未知主机指纹必须立即失败
    let reject_sink = RecordingSink::new(false);
    let _reject_handle = spawn_ssh_session(
        SshConnectRequest {
            session_id: Uuid::new_v4(),
            title: "reject-test".into(),
            host: "127.0.0.1".into(),
            port,
            username: "ops".into(),
            password: Some("Secret#2026".into()),
            private_key_path: None,
            passphrase: None,
            cols: 80,
            rows: 24,
        },
        reject_sink.clone(),
    );
    tokio::time::timeout(Duration::from_secs(5), reject_sink.failed_notify.notified())
        .await
        .expect("host key rejection must fail promptly");
    assert_eq!(reject_sink.verified_keys.lock().unwrap().len(), 1);
    assert!(
        reject_sink.verified_keys.lock().unwrap()[0]
            .fingerprint_sha256
            .starts_with("SHA256:")
    );

    // 2. 接受主机指纹并建立真实 SSH 会话
    let sink = RecordingSink::new(true);
    let handle = spawn_ssh_session(
        SshConnectRequest {
            session_id: Uuid::new_v4(),
            title: "e2e-box".into(),
            host: "127.0.0.1".into(),
            port,
            username: "ops".into(),
            password: Some("Secret#2026".into()),
            private_key_path: None,
            passphrase: None,
            cols: 110,
            rows: 34,
        },
        sink.clone(),
    );
    tokio::time::timeout(Duration::from_secs(5), sink.connected_notify.notified())
        .await
        .expect("SSH session must connect");

    // 停掉后台 Linux 探针以便测试专注验证核心协议链路
    handle.set_monitor_enabled(false);

    // 等待欢迎输出与跨包中文 "稳" + OSC 7 目录到达
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if sink.stdout.lock().unwrap().contains("Welcome DeskHub 稳")
                && sink.cwds.lock().unwrap().iter().any(|c| c == "/var/log")
            {
                break;
            }
            sink.output_notify.notified().await;
        }
    })
    .await
    .expect("must decode split UTF-8 Chinese char and OSC 7 CWD");

    // 3. 发送 PTY 输入验证回显与 OSC 1337 目录切换
    handle.send_input(b"cd_iterm\n".to_vec()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if sink.stdout.lock().unwrap().contains("OK_ITERM")
                && sink.cwds.lock().unwrap().iter().any(|c| c == "/etc/nginx")
            {
                break;
            }
            sink.output_notify.notified().await;
        }
    })
    .await
    .expect("must track iTerm2 OSC 1337 CurrentDir");

    // 4. 独立 exec 通道（stdout + stderr + 非零退出码）
    let out_ok = handle
        .exec("uname -a".into(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out_ok.exit_code, 0);
    assert!(out_ok.stdout.contains("Linux testbox 6.8.0"));

    let out_fail = handle
        .exec("fail_cmd".into(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(out_fail.exit_code, 42);
    assert!(out_fail.stderr.contains("boom stderr"));

    // 5. 同连接复用 SFTP 完整操作：canonicalize("~") -> mkdir -> upload(300KB) -> list_dir -> rename -> chmod -> download -> remove -> rmdir
    let sftp = handle.open_sftp().await.expect("open sftp subsystem");
    assert_eq!(sftp.canonicalize("~").await.unwrap(), "/");

    sftp.mkdir("/configs").await.unwrap();

    // 生成 300KB (> 256KB 单块，触发多块分片传输与进度上报) 测试文件
    let payload: Vec<u8> = (0..(300 * 1024)).map(|i| (i % 251) as u8).collect();
    let payload_len = payload.len() as u64;
    let src_file = local_dir.join("app.bin");
    std::fs::write(&src_file, &payload).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let last_up = Arc::new(AtomicU64::new(0));
    let last_up_clone = last_up.clone();
    sftp.upload_file(&src_file, "/configs/app.bin", cancel.clone(), move |done, total| {
        assert_eq!(total, payload_len);
        last_up_clone.store(done, Ordering::Relaxed);
    })
    .await
    .unwrap();
    assert_eq!(last_up.load(Ordering::Relaxed), payload_len);

    // 目录列表 + 重命名 + chmod
    let listing = sftp.list_dir("/configs").await.unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].name, "app.bin");
    assert_eq!(listing.entries[0].size, payload.len() as u64);

    sftp.rename("/configs/app.bin", "/configs/app-prod.bin")
        .await
        .unwrap();
    sftp.chmod("/configs/app-prod.bin", 0o600).await.unwrap();
    let after_chmod = sftp.list_dir("/configs").await.unwrap();
    assert_eq!(after_chmod.entries[0].name, "app-prod.bin");
    assert_eq!(after_chmod.entries[0].permissions, 0o600);

    // 下载并逐字节比对
    let dl_file = local_dir.join("downloaded.bin");
    sftp.download_file("/configs/app-prod.bin", &dl_file, cancel, |_, _| {})
        .await
        .unwrap();
    let downloaded = std::fs::read(&dl_file).unwrap();
    assert_eq!(downloaded, payload, "downloaded file must match uploaded bytes 100%");

    // 清理远端文件与目录
    sftp.remove("/configs/app-prod.bin", false).await.unwrap();
    sftp.remove("/configs", true).await.unwrap();
    let root_after = sftp.list_dir("/").await.unwrap();
    assert!(root_after.entries.is_empty());

    handle.disconnect();
    let _ = std::fs::remove_dir_all(&temp_dir);
}
