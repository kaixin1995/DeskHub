use std::sync::Arc;

use deskhub_domain::RemoteSessionState;
use uuid::Uuid;

use crate::{RdpBackend, RdpConnectConfig, RdpError, RdpFrameSink, RdpSessionHandle};

/// 返回当前编译环境可用的默认 RDP 后端（FreeRDP 3 存在时自动启用真引擎）。
pub fn default_rdp_backend() -> Arc<dyn RdpBackend> {
    #[cfg(has_freerdp3)]
    {
        Arc::new(real_freerdp::FreeRdp3Backend)
    }
    #[cfg(not(has_freerdp3))]
    {
        Arc::new(stub_freerdp::StubRdpBackend)
    }
}

pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RdpError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| RdpError::ScreenshotFailed(e.to_string()))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| RdpError::ScreenshotFailed(e.to_string()))?;
    }
    Ok(out)
}

/// 高速 64-bit 批量填充 RGBA8888 Alpha 通道为 0xFF（避免逐像素循环开销）。
#[inline]
pub fn force_opaque_rgba_alpha(rgba: &mut [u8]) {
    let (prefix, middle, suffix) = unsafe { rgba.align_to_mut::<u64>() };
    if prefix.is_empty() && suffix.is_empty() {
        // 小端内存布局：RGBA 每像素第 4 字节在 bit 24..31 与 bit 56..63
        const MASK: u64 = 0xFF00_0000_FF00_0000;
        for w in middle {
            *w |= MASK;
        }
    } else {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 0xFF;
        }
    }
}

/// 将 RGBA8888 编码为 Windows 标准 32-bit bottom-up `CF_DIB`（40B BITMAPINFOHEADER + BGRA），供 RDP CLIPRDR 直粘微信/Office/画图。
pub fn encode_rgba_to_dib(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RdpError> {
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err(RdpError::ScreenshotFailed("剪贴板图片尺寸超出安全范围".into()));
    }
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| RdpError::ScreenshotFailed("剪贴板图片字节溢出".into()))?;
    if rgba.len() < pixel_bytes || pixel_bytes > 60 * 1024 * 1024 {
        return Err(RdpError::ScreenshotFailed("剪贴板图片数据无效或超过 60MB".into()));
    }

    let mut out = Vec::with_capacity(40 + pixel_bytes);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight > 0 => bottom-up
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..(height as usize)).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.as_chunks::<4>().0 {
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
            out.push(px[3]); // A
        }
    }
    Ok(out)
}

/// 将 Windows `CF_DIB` / `CF_DIBV5` 解码为紧凑 RGBA8888（支持 32bpp/24bpp、BI_RGB/BI_BITFIELDS、正向/倒向行序）。
pub fn decode_dib_to_rgba(dib: &[u8]) -> Result<(u32, u32, Vec<u8>), RdpError> {
    if dib.len() < 40 {
        return Err(RdpError::ScreenshotFailed("DIB 头长度不足".into()));
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().unwrap()) as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err(RdpError::ScreenshotFailed("DIB header_size 非法".into()));
    }
    let width_i = i32::from_le_bytes(dib[4..8].try_into().unwrap());
    let height_i = i32::from_le_bytes(dib[8..12].try_into().unwrap());
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(dib[16..20].try_into().unwrap());
    let clr_used = u32::from_le_bytes(dib[32..36].try_into().unwrap()) as usize;

    if width_i <= 0 || height_i == 0 {
        return Err(RdpError::ScreenshotFailed("DIB 宽高无效".into()));
    }
    let width = width_i as u32;
    let top_down = height_i < 0;
    let height = height_i.unsigned_abs();
    if width > 8192 || height > 8192 {
        return Err(RdpError::ScreenshotFailed("DIB 尺寸过大".into()));
    }
    if bit_count != 32 && bit_count != 24 {
        return Err(RdpError::ScreenshotFailed(format!("暂不支持 {bit_count}bpp DIB")));
    }
    // BI_RGB = 0, BI_BITFIELDS = 3
    if compression != 0 && compression != 3 {
        return Err(RdpError::ScreenshotFailed(format!("暂不支持压缩 DIB ({compression})")));
    }

    let mut data_offset = header_size;
    if compression == 3 && header_size == 40 {
        // BITMAPINFOHEADER + BI_BITFIELDS 在 40B 头后额外紧跟 12 字节 RGB 掩码
        data_offset = data_offset.saturating_add(12);
    }
    if clr_used > 0 {
        data_offset = data_offset.saturating_add(clr_used.saturating_mul(4));
    }
    if data_offset >= dib.len() {
        return Err(RdpError::ScreenshotFailed("DIB 像素偏移越界".into()));
    }

    let pixels = &dib[data_offset..];
    let src_bpp = (bit_count / 8) as usize;
    let src_stride = ((width as usize) * src_bpp + 3) & !3;
    let needed_src = src_stride
        .checked_mul(height as usize)
        .ok_or_else(|| RdpError::ScreenshotFailed("DIB 步长溢出".into()))?;
    if pixels.len() < needed_src {
        return Err(RdpError::ScreenshotFailed("DIB 像素数据不完整".into()));
    }

    let total_rgba = (width as usize) * (height as usize) * 4;
    if total_rgba > 64 * 1024 * 1024 {
        return Err(RdpError::ScreenshotFailed("DIB 解码后超过 64MB".into()));
    }
    let mut out = vec![0u8; total_rgba];
    for y in 0..(height as usize) {
        let src_y = if top_down { y } else { (height as usize) - 1 - y };
        let src_row = &pixels[src_y * src_stride..src_y * src_stride + (width as usize) * src_bpp];
        let dst_row = &mut out[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        if src_bpp == 4 {
            for (s, d) in src_row.as_chunks::<4>().0.iter().zip(dst_row.as_chunks_mut::<4>().0.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xFF;
            }
        } else {
            for (s, d) in src_row.as_chunks::<3>().0.iter().zip(dst_row.as_chunks_mut::<4>().0.iter_mut()) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 0xFF;
            }
        }
    }
    Ok((width, height, out))
}

#[cfg(has_freerdp3)]
mod real_freerdp {
    use super::*;
    use crate::DirtyRectFrame;
    use bytes::Bytes;
    use deskhub_domain::describe_rdp_disconnect_reason;
    use parking_lot::RwLock;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[repr(C)]
    struct DhRdpSessionOpaque {
        _private: [u8; 0],
    }

    #[repr(C)]
    struct DhRdpConfig {
        host: *const c_char,
        port: u16,
        username: *const c_char,
        domain: *const c_char,
        password: *const c_char,
        width: u32,
        height: u32,
        desktop_scale: u32,
        color_depth: u32,
        performance_flags: u32,
        bitmap_persistence: i32,
        redirect_clipboard: i32,
        redirect_drives: i32,
        redirect_printers: i32,
        redirect_smartcards: i32,
        redirect_audio: i32,
        redirect_microphone: i32,
        keyboard_mode: u32,
        console_session: i32,
        gateway_hostname: *const c_char,
        gateway_port: u16,
        gateway_username: *const c_char,
        gateway_domain: *const c_char,
        gateway_password: *const c_char,
        ignore_certificate: i32,
        connect_timeout_ms: u32,
    }

    #[repr(C)]
    struct DhRdpCallbacks {
        user_data: *mut c_void,
        on_state: Option<unsafe extern "C" fn(*mut c_void, i32, u32, *const c_char)>,
        on_resize: Option<unsafe extern "C" fn(*mut c_void, u32, u32)>,
        on_dirty_rect: Option<unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, u32, *const u8)>,
        on_clipboard_text: Option<unsafe extern "C" fn(*mut c_void, *const c_char, usize)>,
        on_clipboard_dib: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>,
        on_authenticate: Option<
            unsafe extern "C" fn(
                *mut c_void,
                i32,
                *const c_char,
                *const c_char,
                *mut c_char,
                usize,
                *mut c_char,
                usize,
                *mut c_char,
                usize,
            ) -> i32,
        >,
    }

    unsafe extern "C" {
        fn dh_rdp_create(callbacks: *const DhRdpCallbacks) -> *mut DhRdpSessionOpaque;
        fn dh_rdp_run_blocking(session: *mut DhRdpSessionOpaque, config: *const DhRdpConfig) -> i32;
        fn dh_rdp_request_disconnect(session: *mut DhRdpSessionOpaque);
        fn dh_rdp_destroy(session: *mut DhRdpSessionOpaque);
        fn dh_rdp_send_mouse(session: *mut DhRdpSessionOpaque, flags: u16, x: u16, y: u16) -> i32;
        fn dh_rdp_send_key(session: *mut DhRdpSessionOpaque, flags: u16, scancode: u16) -> i32;
        fn dh_rdp_send_unicode(session: *mut DhRdpSessionOpaque, flags: u16, codepoint: u16) -> i32;
        fn dh_rdp_set_clipboard_text(
            session: *mut DhRdpSessionOpaque,
            utf8_text: *const c_char,
            len: usize,
        ) -> i32;
        fn dh_rdp_set_clipboard_dib(
            session: *mut DhRdpSessionOpaque,
            dib_data: *const u8,
            len: usize,
        ) -> i32;
        fn dh_rdp_sync_local_clipboard(session: *mut DhRdpSessionOpaque) -> i32;
        fn dh_rdp_request_resize(
            session: *mut DhRdpSessionOpaque,
            width: u32,
            height: u32,
            desktop_scale: u32,
            device_scale: u32,
        ) -> i32;
        fn dh_rdp_capture_full_rgba(
            session: *mut DhRdpSessionOpaque,
            out_buf: *mut *mut u8,
            out_w: *mut u32,
            out_h: *mut u32,
        ) -> i32;
        fn dh_rdp_free_buffer(buf: *mut u8);
    }

    struct CallbackContext {
        session_id: Uuid,
        sink: Arc<dyn RdpFrameSink>,
        frame_tx: std::sync::mpsc::SyncSender<DirtyRectFrame>,
    }

    unsafe extern "C" fn cb_on_state(
        user_data: *mut c_void,
        state_code: i32,
        reason: u32,
        message: *const c_char,
    ) {
        if user_data.is_null() {
            return;
        }
        let ctx = unsafe { &*(user_data as *const CallbackContext) };
        let state = match state_code {
            1 => RemoteSessionState::Connecting,
            2 => RemoteSessionState::Connected,
            3 => RemoteSessionState::Disconnecting,
            4 => RemoteSessionState::Disconnected,
            6 => RemoteSessionState::Failed,
            _ => RemoteSessionState::Idle,
        };
        let raw_msg = if message.is_null() {
            None
        } else {
            unsafe { CStr::from_ptr(message) }
                .to_str()
                .ok()
                .map(|s| s.to_string())
        };
        let msg = if state == RemoteSessionState::Disconnected && reason != 0 {
            Some(describe_rdp_disconnect_reason(reason))
        } else if raw_msg.as_deref() == Some("Authentication cancelled") {
            Some("已取消身份验证".to_string())
        } else {
            raw_msg
        };
        ctx.sink.on_state(ctx.session_id, state, reason, msg);
    }

    unsafe extern "C" fn cb_on_resize(user_data: *mut c_void, width: u32, height: u32) {
        if user_data.is_null() {
            return;
        }
        let ctx = unsafe { &*(user_data as *const CallbackContext) };
        ctx.sink.on_desktop_resize(ctx.session_id, width, height);
    }

    unsafe extern "C" fn cb_on_dirty_rect(
        user_data: *mut c_void,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        stride: u32,
        rgba_ptr: *const u8,
    ) {
        if user_data.is_null() || rgba_ptr.is_null() || w == 0 || h == 0 {
            return;
        }
        let ctx = unsafe { &*(user_data as *const CallbackContext) };
        let Some(row_bytes) = (w as usize).checked_mul(4) else {
            return;
        };
        let Some(total_bytes) = row_bytes.checked_mul(h as usize) else {
            return;
        };
        let stride_usize = stride as usize;
        if stride_usize < row_bytes {
            return;
        }
        let mut packed = Vec::with_capacity(total_bytes);
        unsafe {
            if stride_usize == row_bytes {
                // 全宽脏矩形快路径：单次连续 memcpy，避免逐行循环开销
                packed.extend_from_slice(std::slice::from_raw_parts(rgba_ptr, total_bytes));
            } else {
                for row in 0..(h as usize) {
                    let src = rgba_ptr.add(row * stride_usize);
                    packed.extend_from_slice(std::slice::from_raw_parts(src, row_bytes));
                }
            }
        }
        // Windows 32bpp 桌面位图（BGRX/RGBX）的 Alpha 字节经常为 0x00；
        // 使用 64-bit 批量位或强制置为 0xFF，提速 4–8x 且确保 Canvas2D 与截图永不因透明通道变黑。
        force_opaque_rgba_alpha(&mut packed);
        // 非阻塞投递到独立帧派发线程，严禁 UI/IPC/WebSocket 反压拖慢 FreeRDP 解码主循环！
        let _ = ctx.frame_tx.try_send(DirtyRectFrame {
            session_id: ctx.session_id,
            x,
            y,
            width: w,
            height: h,
            rgba: Bytes::from(packed),
        });
    }

    unsafe extern "C" fn cb_on_clipboard_text(
        user_data: *mut c_void,
        text_ptr: *const c_char,
        len: usize,
    ) {
        if user_data.is_null() || text_ptr.is_null() || len == 0 {
            return;
        }
        let ctx = unsafe { &*(user_data as *const CallbackContext) };
        let slice = unsafe { std::slice::from_raw_parts(text_ptr as *const u8, len) };
        if let Ok(s) = std::str::from_utf8(slice) {
            ctx.sink.on_clipboard_text(ctx.session_id, s.to_string());
        }
    }

    unsafe extern "C" fn cb_on_clipboard_dib(
        user_data: *mut c_void,
        dib_ptr: *const u8,
        len: usize,
    ) {
        if user_data.is_null() || dib_ptr.is_null() || len < 40 {
            return;
        }
        let ctx = unsafe { &*(user_data as *const CallbackContext) };
        let slice = unsafe { std::slice::from_raw_parts(dib_ptr, len) };
        if let Ok((w, h, rgba)) = decode_dib_to_rgba(slice) {
            ctx.sink.on_clipboard_image(ctx.session_id, w, h, rgba);
        }
    }

    unsafe fn write_c_str_trunc(dst: *mut c_char, cap: usize, value: &str) {
        if dst.is_null() || cap == 0 {
            return;
        }
        let bytes = value.as_bytes();
        let n = bytes.len().min(cap - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, n);
            *dst.add(n) = 0;
        }
    }

    unsafe extern "C" fn cb_on_authenticate(
        user_data: *mut c_void,
        is_gateway: i32,
        current_user: *const c_char,
        current_domain: *const c_char,
        out_user: *mut c_char,
        out_user_cap: usize,
        out_domain: *mut c_char,
        out_domain_cap: usize,
        out_password: *mut c_char,
        out_password_cap: usize,
    ) -> i32 {
        if user_data.is_null() {
            return 0;
        }
        let ctx = unsafe { &*(user_data as *const CallbackContext) };
        let cur_u = if current_user.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(current_user) }
                .to_string_lossy()
                .into_owned()
        };
        let cur_d = if current_domain.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(current_domain) }
                .to_string_lossy()
                .into_owned()
        };
        let req = crate::RdpAuthRequest {
            is_gateway: is_gateway != 0,
            current_username: cur_u,
            current_domain: cur_d,
        };
        let Some(resp) = ctx.sink.on_authenticate(ctx.session_id, req) else {
            return 0;
        };
        unsafe {
            write_c_str_trunc(out_user, out_user_cap, &resp.username);
            write_c_str_trunc(out_domain, out_domain_cap, &resp.domain);
            write_c_str_trunc(out_password, out_password_cap, &resp.password);
        }
        1
    }

    struct RawSessionPtr(*mut DhRdpSessionOpaque);
    unsafe impl Send for RawSessionPtr {}
    unsafe impl Sync for RawSessionPtr {}

    struct SendCbCtx(*mut CallbackContext);
    unsafe impl Send for SendCbCtx {}

    enum RdpInputOp {
        Mouse { flags: u16, x: u16, y: u16 },
        Key { flags: u16, scancode: u16 },
        Unicode { flags: u16, codepoint: u16 },
    }

    pub struct FreeRdp3SessionHandle {
        session_id: Uuid,
        raw: Arc<RwLock<Option<RawSessionPtr>>>,
        input_tx: Arc<parking_lot::Mutex<Option<std::sync::mpsc::Sender<RdpInputOp>>>>,
        stopped: Arc<AtomicBool>,
    }

    impl RdpSessionHandle for FreeRdp3SessionHandle {
        fn session_id(&self) -> Uuid {
            self.session_id
        }

        fn send_mouse(&self, flags: u16, x: u16, y: u16) -> Result<(), RdpError> {
            if self.stopped.load(Ordering::Acquire) {
                return Err(RdpError::NotConnected);
            }
            let guard = self.input_tx.lock();
            let Some(tx) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            tx.send(RdpInputOp::Mouse { flags, x, y })
                .map_err(|_| RdpError::NotConnected)
        }

        fn send_key(&self, flags: u16, scancode: u16) -> Result<(), RdpError> {
            if self.stopped.load(Ordering::Acquire) {
                return Err(RdpError::NotConnected);
            }
            let guard = self.input_tx.lock();
            let Some(tx) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            tx.send(RdpInputOp::Key { flags, scancode })
                .map_err(|_| RdpError::NotConnected)
        }

        fn send_unicode(&self, flags: u16, codepoint: u16) -> Result<(), RdpError> {
            if self.stopped.load(Ordering::Acquire) {
                return Err(RdpError::NotConnected);
            }
            let guard = self.input_tx.lock();
            let Some(tx) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            tx.send(RdpInputOp::Unicode { flags, codepoint })
                .map_err(|_| RdpError::NotConnected)
        }

        fn set_clipboard_text(&self, text: &str) -> Result<(), RdpError> {
            let guard = self.raw.read();
            let Some(ptr) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            let rc = unsafe {
                dh_rdp_set_clipboard_text(ptr.0, text.as_ptr() as *const c_char, text.len())
            };
            if rc == 0 { Ok(()) } else { Err(RdpError::NotConnected) }
        }

        fn set_clipboard_rgba(&self, width: u32, height: u32, rgba: &[u8]) -> Result<(), RdpError> {
            let dib = encode_rgba_to_dib(width, height, rgba)?;
            let guard = self.raw.read();
            let Some(ptr) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            let rc = unsafe { dh_rdp_set_clipboard_dib(ptr.0, dib.as_ptr(), dib.len()) };
            if rc == 0 { Ok(()) } else { Err(RdpError::NotConnected) }
        }

        fn sync_local_clipboard(&self) -> Result<(), RdpError> {
            let guard = self.raw.read();
            let Some(ptr) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            let rc = unsafe { dh_rdp_sync_local_clipboard(ptr.0) };
            if rc == 0 { Ok(()) } else { Err(RdpError::NotConnected) }
        }

        fn request_resize(&self, width: u32, height: u32, desktop_scale: u32) -> Result<(), RdpError> {
            let (w, h) = deskhub_win32::normalize_rdp_size(width, height);
            let guard = self.raw.read();
            let Some(ptr) = guard.as_ref() else {
                return Err(RdpError::NotConnected);
            };
            let rc = unsafe { dh_rdp_request_resize(ptr.0, w, h, desktop_scale, 100) };
            if rc == 0 { Ok(()) } else { Err(RdpError::NotConnected) }
        }

        fn capture_rgba(&self) -> Result<(u32, u32, Vec<u8>), RdpError> {
            let mut buf: *mut u8 = std::ptr::null_mut();
            let mut w: u32 = 0;
            let mut h: u32 = 0;
            {
                let guard = self.raw.read();
                let Some(ptr) = guard.as_ref() else {
                    return Err(RdpError::NotConnected);
                };
                let rc = unsafe { dh_rdp_capture_full_rgba(ptr.0, &mut buf, &mut w, &mut h) };
                if rc != 0 || buf.is_null() || w == 0 || h == 0 {
                    return Err(RdpError::ScreenshotFailed("无法获取 RDP 帧缓冲".into()));
                }
            }
            let Some(len) = (w as usize).checked_mul(h as usize).and_then(|n| n.checked_mul(4)) else {
                unsafe { dh_rdp_free_buffer(buf) };
                return Err(RdpError::ScreenshotFailed("RDP 截图尺寸溢出".into()));
            };
            let mut rgba = unsafe { std::slice::from_raw_parts(buf, len) }.to_vec();
            unsafe { dh_rdp_free_buffer(buf) };
            force_opaque_rgba_alpha(&mut rgba);
            Ok((w, h, rgba))
        }

        fn capture_png(&self) -> Result<Vec<u8>, RdpError> {
            // 在锁外执行 CPU 密集型 PNG 压缩，避免阻塞键鼠输入与断线清理
            let (w, h, rgba) = self.capture_rgba()?;
            encode_rgba_to_png(w, h, &rgba)
        }

        fn disconnect(&self) {
            if !self.stopped.swap(true, Ordering::SeqCst) {
                *self.input_tx.lock() = None;
                let guard = self.raw.read();
                if let Some(ptr) = guard.as_ref() {
                    unsafe { dh_rdp_request_disconnect(ptr.0) };
                }
            }
        }
    }

    pub struct FreeRdp3Backend;

    impl RdpBackend for FreeRdp3Backend {
        fn name(&self) -> &'static str {
            "FreeRDP 3"
        }

        fn is_real_engine(&self) -> bool {
            true
        }

        fn connect(
            &self,
            config: RdpConnectConfig,
            sink: Arc<dyn RdpFrameSink>,
        ) -> Result<Arc<dyn RdpSessionHandle>, RdpError> {
            let session_id = config.session_id;
            let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<DirtyRectFrame>(32);
            let frame_sink = sink.clone();
            let _ = std::thread::Builder::new()
                .name(format!("deskhub-rdp-tx-{}", &session_id.simple().to_string()[..8]))
                .spawn(move || {
                    while let Ok(frame) = frame_rx.recv() {
                        frame_sink.on_dirty_rect(frame);
                    }
                });
            let cb_ctx = Box::into_raw(Box::new(CallbackContext {
                session_id,
                sink,
                frame_tx,
            }));
            let callbacks = DhRdpCallbacks {
                user_data: cb_ctx as *mut c_void,
                on_state: Some(cb_on_state),
                on_resize: Some(cb_on_resize),
                on_dirty_rect: Some(cb_on_dirty_rect),
                on_clipboard_text: Some(cb_on_clipboard_text),
                on_clipboard_dib: Some(cb_on_clipboard_dib),
                on_authenticate: Some(cb_on_authenticate),
            };

            let raw_ptr = unsafe { dh_rdp_create(&callbacks) };
            if raw_ptr.is_null() {
                unsafe { drop(Box::from_raw(cb_ctx)) };
                return Err(RdpError::ConnectFailed("dh_rdp_create 返回空指针".into()));
            }

            let raw_holder = Arc::new(RwLock::new(Some(RawSessionPtr(raw_ptr))));
            let stopped = Arc::new(AtomicBool::new(false));
            let (in_tx, in_rx) = std::sync::mpsc::channel::<RdpInputOp>();
            let input_tx_holder = Arc::new(parking_lot::Mutex::new(Some(in_tx)));

            // 每会话独立 FIFO 键鼠/Unicode 派发线程：确保 Shift+键、鼠标移动+点击、中文 IME 严格保序且零阻塞主线程
            let input_raw = raw_holder.clone();
            let input_stopped = stopped.clone();
            let _ = std::thread::Builder::new()
                .name(format!("deskhub-rdp-in-{}", &session_id.simple().to_string()[..8]))
                .spawn(move || {
                    while let Ok(op) = in_rx.recv() {
                        if input_stopped.load(Ordering::Acquire) {
                            break;
                        }
                        let guard = input_raw.read();
                        let Some(ptr) = guard.as_ref() else {
                            break;
                        };
                        unsafe {
                            match op {
                                RdpInputOp::Mouse { flags, x, y } => {
                                    let _ = dh_rdp_send_mouse(ptr.0, flags, x, y);
                                }
                                RdpInputOp::Key { flags, scancode } => {
                                    let _ = dh_rdp_send_key(ptr.0, flags, scancode);
                                }
                                RdpInputOp::Unicode { flags, codepoint } => {
                                    let _ = dh_rdp_send_unicode(ptr.0, flags, codepoint);
                                }
                            }
                        }
                    }
                });

            let thread_holder = raw_holder.clone();
            let thread_input_tx = input_tx_holder.clone();
            let thread_stopped = stopped.clone();
            let thread_ptr = RawSessionPtr(raw_ptr);
            let thread_cb = SendCbCtx(cb_ctx);

            // 红线 #9：FreeRDP 3 事件循环和清理全程在独立 OS 线程运行，严禁阻塞 UI 线程
            std::thread::Builder::new()
                .name(format!("deskhub-rdp-{}", &session_id.simple().to_string()[..8]))
                .spawn(move || {
                    let thread_ptr = thread_ptr;
                    let thread_cb = thread_cb;
                    let c_host = CString::new(config.host.as_str()).unwrap_or_default();
                    let c_user = config.username.as_deref().and_then(|s| CString::new(s).ok());
                    let c_domain = config.domain.as_deref().and_then(|s| CString::new(s).ok());
                    let c_pass = config.password.as_deref().and_then(|s| CString::new(s).ok());
                    let c_gw = config.gateway_hostname.as_deref().and_then(|s| CString::new(s).ok());
                    let c_gw_user = config.gateway_username.as_deref().and_then(|s| CString::new(s).ok());
                    let c_gw_domain = config.gateway_domain.as_deref().and_then(|s| CString::new(s).ok());
                    let c_gw_pass = config.gateway_password.as_deref().and_then(|s| CString::new(s).ok());
                    let (w, h) = deskhub_win32::normalize_rdp_size(config.width, config.height);

                    let c_cfg = DhRdpConfig {
                        host: c_host.as_ptr(),
                        port: config.port,
                        username: c_user.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        domain: c_domain.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        password: c_pass.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        width: w,
                        height: h,
                        desktop_scale: 100,
                        color_depth: config.settings.color_depth as u32,
                        performance_flags: config.settings.compute_performance_flags(),
                        bitmap_persistence: i32::from(config.settings.bitmap_persistence),
                        redirect_clipboard: i32::from(config.settings.redirect_clipboard),
                        redirect_drives: i32::from(config.settings.redirect_drives),
                        redirect_printers: i32::from(config.settings.redirect_printers),
                        redirect_smartcards: i32::from(config.settings.redirect_smart_cards),
                        redirect_audio: config.settings.audio as i32,
                        redirect_microphone: i32::from(config.settings.redirect_microphone),
                        // 严格对齐 FreeRDP 3 `KEYBOARD_HOOK_*` 枚举（LOCAL=0, REMOTE=1, FULLSCREEN_ONLY=2）
                        keyboard_mode: match config.settings.keyboard {
                            deskhub_domain::KeyboardHookMode::OnLocal => 0,
                            deskhub_domain::KeyboardHookMode::OnRemote => 1,
                            deskhub_domain::KeyboardHookMode::OnFullScreen => 2,
                        },
                        console_session: i32::from(config.settings.connect_to_administer_server),
                        gateway_hostname: c_gw.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        gateway_port: config.gateway_port,
                        gateway_username: c_gw_user.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        gateway_domain: c_gw_domain.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        gateway_password: c_gw_pass.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                        ignore_certificate: i32::from(config.ignore_certificate),
                        connect_timeout_ms: 45_000,
                    };

                    unsafe {
                        let _ = dh_rdp_run_blocking(thread_ptr.0, &c_cfg);
                    }

                    // 严格在退出事件循环后先关闭输入队列并获取独占写锁清空外部引用，确保所有并发读锁调用退出后再销毁原生内存（红线 #8/#9）
                    thread_stopped.store(true, Ordering::SeqCst);
                    *thread_input_tx.lock() = None;
                    {
                        let mut guard = thread_holder.write();
                        *guard = None;
                    }
                    unsafe {
                        dh_rdp_destroy(thread_ptr.0);
                        drop(Box::from_raw(thread_cb.0));
                    }
                })
                .map_err(|e| {
                    stopped.store(true, Ordering::SeqCst);
                    *input_tx_holder.lock() = None;
                    *raw_holder.write() = None;
                    unsafe {
                        dh_rdp_destroy(raw_ptr);
                        drop(Box::from_raw(cb_ctx));
                    }
                    RdpError::ConnectFailed(format!("创建 RDP 线程失败：{e}"))
                })?;

            Ok(Arc::new(FreeRdp3SessionHandle {
                session_id,
                raw: raw_holder,
                input_tx: input_tx_holder,
                stopped,
            }))
        }
    }
}

#[cfg(not(has_freerdp3))]
mod stub_freerdp {
    use super::*;
    use crate::DirtyRectFrame;
    use bytes::Bytes;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    pub struct StubRdpBackend;
    struct StubHandle {
        session_id: Uuid,
        stop: Arc<AtomicBool>,
    }

    impl RdpSessionHandle for StubHandle {
        fn session_id(&self) -> Uuid { self.session_id }
        fn send_mouse(&self, _flags: u16, _x: u16, _y: u16) -> Result<(), RdpError> { Ok(()) }
        fn send_key(&self, _flags: u16, _scancode: u16) -> Result<(), RdpError> { Ok(()) }
        fn send_unicode(&self, _flags: u16, _codepoint: u16) -> Result<(), RdpError> { Ok(()) }
        fn set_clipboard_text(&self, _text: &str) -> Result<(), RdpError> { Ok(()) }
        fn request_resize(&self, _w: u32, _h: u32, _s: u32) -> Result<(), RdpError> { Ok(()) }
        fn capture_rgba(&self) -> Result<(u32, u32, Vec<u8>), RdpError> {
            Err(RdpError::BackendUnavailable("FreeRDP 3 尚未构建".into()))
        }
        fn capture_png(&self) -> Result<Vec<u8>, RdpError> {
            Err(RdpError::BackendUnavailable("FreeRDP 3 尚未构建".into()))
        }
        fn disconnect(&self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    impl RdpBackend for StubRdpBackend {
        fn name(&self) -> &'static str {
            "Stub (FreeRDP 3 未安装)"
        }
        fn is_real_engine(&self) -> bool {
            false
        }
        fn connect(
            &self,
            config: RdpConnectConfig,
            sink: Arc<dyn RdpFrameSink>,
        ) -> Result<Arc<dyn RdpSessionHandle>, RdpError> {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = stop.clone();
            let sid = config.session_id;
            let (w, h) = deskhub_win32::normalize_rdp_size(config.width, config.height);
            std::thread::spawn(move || {
                sink.on_state(sid, RemoteSessionState::Connecting, 0, None);
                sink.on_desktop_resize(sid, w, h);
                sink.on_state(sid, RemoteSessionState::Connected, 0, Some("Stub 帧流模式（待链接 FreeRDP 3）".into()));
                let mut tick = 0u32;
                while !stop_flag.load(Ordering::SeqCst) {
                    let rw = 160u32.min(w);
                    let rh = 120u32.min(h);
                    let rx = (tick * 24) % (w.saturating_sub(rw).max(1));
                    let ry = (tick * 16) % (h.saturating_sub(rh).max(1));
                    let mut rgba = vec![0u8; (rw * rh * 4) as usize];
                    for px in rgba.chunks_exact_mut(4) {
                        px[0] = ((tick * 7) % 255) as u8;
                        px[1] = 120;
                        px[2] = 220;
                        px[3] = 255;
                    }
                    sink.on_dirty_rect(DirtyRectFrame {
                        session_id: sid,
                        x: rx,
                        y: ry,
                        width: rw,
                        height: rh,
                        rgba: Bytes::from(rgba),
                    });
                    tick = tick.wrapping_add(1);
                    std::thread::sleep(Duration::from_millis(33));
                }
                sink.on_state(sid, RemoteSessionState::Disconnected, 1, None);
            });
            Ok(Arc::new(StubHandle { session_id: sid, stop }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    #[test]
    fn freerdp3_engine_is_active_when_linked() {
        let backend = default_rdp_backend();
        #[cfg(has_freerdp3)]
        {
            assert!(backend.is_real_engine());
            assert_eq!(backend.name(), "FreeRDP 3");
        }
        let _ = backend.name();
    }

    #[cfg(has_freerdp3)]
    struct TestRdpSink {
        events: Mutex<Vec<(RemoteSessionState, u32, Option<String>)>>,
    }

    #[cfg(has_freerdp3)]
    impl RdpFrameSink for TestRdpSink {
        fn on_state(
            &self,
            _session_id: Uuid,
            state: RemoteSessionState,
            disconnect_reason: u32,
            message: Option<String>,
        ) {
            self.events
                .lock()
                .unwrap()
                .push((state, disconnect_reason, message));
        }
        fn on_desktop_resize(&self, _session_id: Uuid, _width: u32, _height: u32) {}
        fn on_dirty_rect(&self, _frame: crate::DirtyRectFrame) {}
        fn on_clipboard_text(&self, _session_id: Uuid, _text: String) {}
    }

    #[cfg(has_freerdp3)]
    #[test]
    fn freerdp3_preconnect_and_channels_load_without_config_error() {
        // 回归测试：验证静态 addin provider 注册与 LoadChannels 回调生效，
        // 即使开启位图持久缓存/音频/剪贴板也绝不再触发 PRE_CONNECT_FAILED。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });

        let settings = deskhub_domain::ServerSettings {
            bitmap_persistence: true,
            redirect_clipboard: true,
            audio: deskhub_domain::AudioRedirection::from_i32(0),
            color_depth: 32,
            ..Default::default()
        };

        let sink = Arc::new(TestRdpSink {
            events: Mutex::new(Vec::new()),
        });
        let backend = default_rdp_backend();
        let handle = backend
            .connect(
                RdpConnectConfig {
                    session_id: Uuid::new_v4(),
                    title: "preconnect-regression".into(),
                    host: "127.0.0.1".into(),
                    port,
                    username: Some("administrator".into()),
                    domain: None,
                    password: Some("dummy".into()),
                    width: 1366,
                    height: 820,
                    settings,
                    gateway_hostname: None,
                    gateway_port: 443,
                    gateway_username: None,
                    gateway_domain: None,
                    gateway_password: None,
                    ignore_certificate: true,
                },
                sink.clone(),
            )
            .expect("connect should spawn FreeRDP worker");

        let deadline = Instant::now() + Duration::from_secs(10);
        let final_msg = loop {
            let evs = sink.events.lock().unwrap().clone();
            if let Some((_, _, msg)) = evs.iter().find(|(s, _, _)| *s == RemoteSessionState::Failed) {
                break msg.clone().unwrap_or_default();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for FreeRDP transport close: {evs:?}"
            );
            std::thread::sleep(Duration::from_millis(40));
        };
        handle.disconnect();
        let _ = acceptor.join();

        assert!(
            !final_msg.contains("PRE_CONNECT_FAILED")
                && !final_msg.contains("A configuration error prevented"),
            "FreeRDP PreConnect/LoadChannels failed unexpectedly: {final_msg}"
        );
    }

    #[cfg(has_freerdp3)]
    #[test]
    fn freerdp3_rapid_connect_disconnect_and_clipboard_sync_never_deadlock() {
        let backend = default_rdp_backend();
        for _ in 0..8 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    drop(stream);
                }
            });
            let sink = Arc::new(TestRdpSink {
                events: Mutex::new(Vec::new()),
            });
            let handle = backend
                .connect(
                    RdpConnectConfig {
                        session_id: Uuid::new_v4(),
                        title: "cliprdr-lifecycle".into(),
                        host: "127.0.0.1".into(),
                        port,
                        username: Some("tester".into()),
                        domain: None,
                        password: Some("dummy".into()),
                        width: 1280,
                        height: 720,
                        settings: deskhub_domain::ServerSettings {
                            redirect_clipboard: true,
                            ..Default::default()
                        },
                        gateway_hostname: None,
                        gateway_port: 443,
                        gateway_username: None,
                        gateway_domain: None,
                        gateway_password: None,
                        ignore_certificate: true,
                    },
                    sink,
                )
                .expect("spawn FreeRDP session");
            let _ = handle.sync_local_clipboard();
            handle.disconnect();
            // Wake acceptor if disconnect() aborted before FreeRDP opened the loopback TCP socket.
            let _ = std::net::TcpStream::connect(("127.0.0.1", port));
            let _ = acceptor.join();
        }
    }
}
