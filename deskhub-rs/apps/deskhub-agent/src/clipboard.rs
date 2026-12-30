//! Bidirectional Windows clipboard sync (UTF-8 text + lossless PNG image) with zero-allocation
//! `GetClipboardSequenceNumber` change probing.

use std::sync::{Mutex, OnceLock};

use kuku_remote::HostClipboardSnapshot;

const MAX_CLIPBOARD_IMG_DIM: usize = 8192;
const MAX_CLIPBOARD_IMG_BYTES: usize = 64 * 1024 * 1024;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 256 * 1024;

fn clipboard_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(target_os = "windows")]
pub fn clipboard_sequence_number() -> u64 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() as u64 }
}

#[cfg(not(target_os = "windows"))]
pub fn clipboard_sequence_number() -> u64 {
    0
}

fn open_clipboard_with_retry() -> Result<arboard::Clipboard, String> {
    let mut last_err = String::new();
    for attempt in 0..6 {
        match arboard::Clipboard::new() {
            Ok(cb) => return Ok(cb),
            Err(e) => {
                last_err = e.to_string();
                if attempt < 5 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
    }
    Err(last_err)
}

pub fn read_clipboard_text() -> Result<String, String> {
    let _g = clipboard_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut cb = open_clipboard_with_retry()?;
    match cb.get_text() {
        Ok(t) if t.len() <= MAX_CLIPBOARD_TEXT_BYTES => Ok(t),
        Ok(_) => Ok(String::new()),
        Err(_) => Ok(String::new()),
    }
}

pub fn write_clipboard_text(text: &str) -> Result<(), String> {
    let _g = clipboard_lock().lock().unwrap_or_else(|e| e.into_inner());
    for attempt in 0..6 {
        match open_clipboard_with_retry().and_then(|mut cb| {
            cb.set_text(text.to_owned()).map_err(|e| e.to_string())
        }) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 5 => {
                let _ = e;
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn read_clipboard_snapshot() -> Option<HostClipboardSnapshot> {
    let seq = clipboard_sequence_number();
    let _g = clipboard_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut cb = open_clipboard_with_retry().ok()?;

    if let Ok(text) = cb.get_text()
        && !text.is_empty()
        && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
    {
        return Some(HostClipboardSnapshot {
            text: Some(text),
            files: Vec::new(),
            image_png: None,
            seq,
            updated_at_ms: now_ms(),
        });
    }

    if let Ok(img) = cb.get_image()
        && img.width > 0
        && img.height > 0
        && img.width <= MAX_CLIPBOARD_IMG_DIM
        && img.height <= MAX_CLIPBOARD_IMG_DIM
    {
        let expected = img
            .width
            .checked_mul(img.height)
            .and_then(|n| n.checked_mul(4))
            .unwrap_or(usize::MAX);
        if expected <= MAX_CLIPBOARD_IMG_BYTES && img.bytes.len() == expected {
            let mut png_buf = Vec::new();
            let ok = {
                let mut enc = png::Encoder::new(&mut png_buf, img.width as u32, img.height as u32);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.write_header()
                    .and_then(|mut w| w.write_image_data(&img.bytes))
                    .is_ok()
            };
            if ok && !png_buf.is_empty() {
                return Some(HostClipboardSnapshot {
                    text: None,
                    files: Vec::new(),
                    image_png: Some(png_buf),
                    seq,
                    updated_at_ms: now_ms(),
                });
            }
        }
    }

    Some(HostClipboardSnapshot {
        text: None,
        files: Vec::new(),
        image_png: None,
        seq,
        updated_at_ms: now_ms(),
    })
}

pub fn write_clipboard_image_png(png_bytes: &[u8]) -> Result<(), String> {
    let (width, height, rgba) = decode_png_rgba_bounded(png_bytes)
        .ok_or_else(|| "invalid or oversized PNG clipboard payload".to_owned())?;
    let _g = clipboard_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut cb = open_clipboard_with_retry()?;
    cb.set_image(arboard::ImageData {
        width: width as usize,
        height: height as usize,
        bytes: std::borrow::Cow::Owned(rgba),
    })
    .map_err(|e| e.to_string())
}

fn decode_png_rgba_bounded(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(
        png::Transformations::STRIP_16
            | png::Transformations::EXPAND
            | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let hdr = reader.info();
    let width = hdr.width as usize;
    let height = hdr.height as usize;
    if width == 0
        || height == 0
        || width > MAX_CLIPBOARD_IMG_DIM
        || height > MAX_CLIPBOARD_IMG_DIM
    {
        return None;
    }
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if expected > MAX_CLIPBOARD_IMG_BYTES {
        return None;
    }
    let out_sz = reader.output_buffer_size();
    if out_sz == 0 || out_sz > MAX_CLIPBOARD_IMG_BYTES {
        return None;
    }
    let mut raw = vec![0u8; out_sz];
    let info = reader.next_frame(&mut raw).ok()?;
    raw.truncate(info.buffer_size());
    let pixels = (info.width as usize).checked_mul(info.height as usize)?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixels * 4);
            for &g in &raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    if rgba.len() != expected {
        return None;
    }
    Some((info.width, info.height, rgba))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
