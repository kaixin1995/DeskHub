//! Windows native input injection (`SendInput` for mouse/wheel/USB HID keyboard/UTF-16 text),
//! real-time cursor shape sync (`GetCursorInfo`), and OS shortcut combos (`SendSAS` / `LockWorkStation`).

use std::collections::HashSet;

use kuku_proto::{
    CursorShapeKind, CursorShapeSync, HID_LOCK_FLAG_CAPS_ON, HID_LOCK_FLAG_CAPS_SYNC,
    HID_LOCK_FLAG_NUM_ON, HID_LOCK_FLAG_NUM_SYNC, KrpInputPacket,
};
use parking_lot::Mutex;

use crate::capture::{MonitorDescriptor, bind_current_thread_to_active_input_desktop};

pub struct InputInjector {
    prev_buttons: Mutex<u8>,
    held_hid_keys: Mutex<HashSet<u16>>,
}

impl Default for InputInjector {
    fn default() -> Self {
        Self {
            prev_buttons: Mutex::new(0),
            held_hid_keys: Mutex::new(HashSet::new()),
        }
    }
}

impl InputInjector {
    pub fn dispatch(&self, mon: Option<&MonitorDescriptor>, packet: KrpInputPacket) -> Result<(), String> {
        let _ = bind_current_thread_to_active_input_desktop();
        match packet {
            KrpInputPacket::PointerMouse {
                relative,
                buttons,
                x_or_dx,
                y_or_dy,
            } => {
                self.inject_pointer(mon, relative, buttons, x_or_dx, y_or_dy);
                Ok(())
            }
            KrpInputPacket::WheelScroll {
                line_units,
                dx,
                dy,
                ..
            } => {
                self.inject_wheel(line_units, dx, dy);
                Ok(())
            }
            KrpInputPacket::HidKey {
                usb_hid_usage,
                pressed,
                modifiers: _,
                lock_flags,
            } => {
                self.inject_hid_key(usb_hid_usage, pressed, lock_flags);
                Ok(())
            }
            KrpInputPacket::TextCommit(text) => {
                self.inject_unicode_text(&text);
                Ok(())
            }
            KrpInputPacket::ReleaseAll => {
                self.release_all();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn release_all(&self) {
        let prev = {
            let mut g = self.prev_buttons.lock();
            let old = *g;
            *g = 0;
            old
        };
        if prev != 0 {
            send_mouse_button_transitions(prev, 0);
        }
        let keys: Vec<u16> = self.held_hid_keys.lock().drain().collect();
        for usage in keys {
            if let Some((vk, scan, ext)) = hid_usage_to_win32(usage) {
                send_key_input(vk, scan, ext, false);
            }
        }
        // Defensively release standard modifiers
        for usage in [0xE0u16, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7] {
            if let Some((vk, scan, ext)) = hid_usage_to_win32(usage) {
                send_key_input(vk, scan, ext, false);
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn inject_pointer(
        &self,
        mon: Option<&MonitorDescriptor>,
        relative: bool,
        buttons: u8,
        x_or_dx: i32,
        y_or_dy: i32,
    ) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
            MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };

        let mut inputs: Vec<INPUT> = Vec::with_capacity(4);
        if relative {
            if x_or_dx != 0 || y_or_dy != 0 {
                inputs.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: x_or_dx,
                            dy: y_or_dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
        } else {
            let (vx, vy, vw, vh) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
                )
            };
            let nx = (x_or_dx.clamp(0, 65535) as f64) / 65535.0;
            let ny = (y_or_dy.clamp(0, 65535) as f64) / 65535.0;
            let (px, py) = if let Some(m) = mon {
                (
                    f64::from(m.origin_x) + nx * f64::from(m.width.saturating_sub(1).max(1)),
                    f64::from(m.origin_y) + ny * f64::from(m.height.saturating_sub(1).max(1)),
                )
            } else {
                (
                    f64::from(vx) + nx * f64::from(vw.saturating_sub(1).max(1)),
                    f64::from(vy) + ny * f64::from(vh.saturating_sub(1).max(1)),
                )
            };
            let abs_x = (((px - f64::from(vx)) * 65535.0) / f64::from(vw.saturating_sub(1).max(1)))
                .round()
                .clamp(0.0, 65535.0) as i32;
            let abs_y = (((py - f64::from(vy)) * 65535.0) / f64::from(vh.saturating_sub(1).max(1)))
                .round()
                .clamp(0.0, 65535.0) as i32;

            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: abs_x,
                        dy: abs_y,
                        mouseData: 0,
                        dwFlags: MOUSE_EVENT_FLAGS(
                            MOUSEEVENTF_MOVE.0 | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0,
                        ),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }

        if !inputs.is_empty() {
            unsafe {
                let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }

        let prev = {
            let mut g = self.prev_buttons.lock();
            let old = *g;
            *g = buttons;
            old
        };
        if prev != buttons {
            send_mouse_button_transitions(prev, buttons);
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn inject_pointer(
        &self,
        _mon: Option<&MonitorDescriptor>,
        _relative: bool,
        _buttons: u8,
        _x_or_dx: i32,
        _y_or_dy: i32,
    ) {
    }

    #[cfg(target_os = "windows")]
    fn inject_wheel(&self, line_units: bool, dx: f32, dy: f32) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL, MOUSEINPUT,
            SendInput,
        };
        let mut inputs = Vec::with_capacity(2);
        let scale = if line_units { 120.0 } else { 1.0 };
        let v = (dy * scale).round() as i32;
        if v != 0 {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: v as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        let h = (-dx * scale).round() as i32;
        if h != 0 {
            inputs.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: h as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if !inputs.is_empty() {
            unsafe {
                let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn inject_wheel(&self, _line_units: bool, _dx: f32, _dy: f32) {}

    fn inject_hid_key(&self, usage: u16, pressed: bool, lock_flags: u8) {
        #[cfg(target_os = "windows")]
        if pressed && lock_flags != 0 && usage != 0x39 && usage != 0x53 {
            sync_lock_keys(lock_flags);
        }
        let Some((vk, scan, ext)) = hid_usage_to_win32(usage) else {
            return;
        };
        if pressed {
            self.held_hid_keys.lock().insert(usage);
        } else {
            self.held_hid_keys.lock().remove(&usage);
        }
        send_key_input(vk, scan, ext, pressed);
    }

    #[cfg(target_os = "windows")]
    fn inject_unicode_text(&self, text: &str) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
            KEYEVENTF_UNICODE, SendInput, VIRTUAL_KEY,
        };
        if text.is_empty() {
            return;
        }
        let mut inputs = Vec::with_capacity(text.len() * 2);
        for unit in text.encode_utf16() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYBD_EVENT_FLAGS(KEYEVENTF_UNICODE.0 | KEYEVENTF_KEYUP.0),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            });
        }
        if !inputs.is_empty() {
            unsafe {
                let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn inject_unicode_text(&self, _text: &str) {}
}

/// Compensates for Windows left-handed mouse setting (`SM_SWAPBUTTON != 0`): `win32k` swaps
/// physical left/right button events from `SendInput` before delivering `WM_LBUTTON*`/`WM_RBUTTON*`,
/// so pre-swapping logical primary/secondary buttons preserves exact logical click semantics.
#[inline]
pub fn map_logical_mouse_buttons_for_win32(left: bool, right: bool, swapped: bool) -> (bool, bool) {
    if swapped { (right, left) } else { (left, right) }
}

#[cfg(target_os = "windows")]
fn win_mouse_buttons_swapped() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 }
}

#[cfg(target_os = "windows")]
fn send_mouse_button_transitions(prev: u8, next: u8) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
    };
    let swapped = win_mouse_buttons_swapped();
    let (prev_l, prev_r) =
        map_logical_mouse_buttons_for_win32((prev & 0x01) != 0, (prev & 0x02) != 0, swapped);
    let (next_l, next_r) =
        map_logical_mouse_buttons_for_win32((next & 0x01) != 0, (next & 0x02) != 0, swapped);

    let mut inputs = Vec::with_capacity(6);
    let mut push_btn = |flags, data: u32| {
        inputs.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    };

    if !prev_l && next_l {
        push_btn(MOUSEEVENTF_LEFTDOWN, 0);
    } else if prev_l && !next_l {
        push_btn(MOUSEEVENTF_LEFTUP, 0);
    }
    if !prev_r && next_r {
        push_btn(MOUSEEVENTF_RIGHTDOWN, 0);
    } else if prev_r && !next_r {
        push_btn(MOUSEEVENTF_RIGHTUP, 0);
    }
    if (prev & 0x04) == 0 && (next & 0x04) != 0 {
        push_btn(MOUSEEVENTF_MIDDLEDOWN, 0);
    } else if (prev & 0x04) != 0 && (next & 0x04) == 0 {
        push_btn(MOUSEEVENTF_MIDDLEUP, 0);
    }
    if (prev & 0x08) == 0 && (next & 0x08) != 0 {
        push_btn(MOUSEEVENTF_XDOWN, 1);
    } else if (prev & 0x08) != 0 && (next & 0x08) == 0 {
        push_btn(MOUSEEVENTF_XUP, 1);
    }
    if (prev & 0x10) == 0 && (next & 0x10) != 0 {
        push_btn(MOUSEEVENTF_XDOWN, 2);
    } else if (prev & 0x10) != 0 && (next & 0x10) == 0 {
        push_btn(MOUSEEVENTF_XUP, 2);
    }

    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn send_mouse_button_transitions(_prev: u8, _next: u8) {}

#[cfg(target_os = "windows")]
fn sync_lock_keys(lock_flags: u8) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL, VK_NUMLOCK};
    if (lock_flags & HID_LOCK_FLAG_CAPS_SYNC) != 0 {
        let want_on = (lock_flags & HID_LOCK_FLAG_CAPS_ON) != 0;
        let cur_on = (unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1) != 0;
        if cur_on != want_on {
            send_key_input(0x14, 0x3A, false, true);
            send_key_input(0x14, 0x3A, false, false);
        }
    }
    if (lock_flags & HID_LOCK_FLAG_NUM_SYNC) != 0 {
        let want_on = (lock_flags & HID_LOCK_FLAG_NUM_ON) != 0;
        let cur_on = (unsafe { GetKeyState(i32::from(VK_NUMLOCK.0)) } & 1) != 0;
        if cur_on != want_on {
            send_key_input(0x90, 0x45, true, true);
            send_key_input(0x90, 0x45, true, false);
        }
    }
}

#[cfg(target_os = "windows")]
fn send_key_input(vk: u16, scan: u16, extended: bool, pressed: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, SendInput, VIRTUAL_KEY,
    };
    let mut flags = 0u32;
    if scan != 0 {
        flags |= KEYEVENTF_SCANCODE.0;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY.0;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP.0;
    }
    let inp = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: if scan == 0 {
                    VIRTUAL_KEY(vk)
                } else {
                    VIRTUAL_KEY(0)
                },
                wScan: scan,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
    }
}

#[cfg(not(target_os = "windows"))]
fn send_key_input(_vk: u16, _scan: u16, _extended: bool, _pressed: bool) {}

/// Maps USB HID Keyboard Usage Page `0x07` code to `(Win32 VK, Hardware ScanCode, Extended)`.
pub fn hid_usage_to_win32(usage: u16) -> Option<(u16, u16, bool)> {
    let tuple = match usage {
        // Letters A..Z (0x04..=0x1D)
        0x04 => (0x41, 0x1E, false), // A
        0x05 => (0x42, 0x30, false), // B
        0x06 => (0x43, 0x2E, false), // C
        0x07 => (0x44, 0x20, false), // D
        0x08 => (0x45, 0x12, false), // E
        0x09 => (0x46, 0x21, false), // F
        0x0A => (0x47, 0x22, false), // G
        0x0B => (0x48, 0x23, false), // H
        0x0C => (0x49, 0x17, false), // I
        0x0D => (0x4A, 0x24, false), // J
        0x0E => (0x4B, 0x25, false), // K
        0x0F => (0x4C, 0x26, false), // L
        0x10 => (0x4D, 0x32, false), // M
        0x11 => (0x4E, 0x31, false), // N
        0x12 => (0x4F, 0x18, false), // O
        0x13 => (0x50, 0x19, false), // P
        0x14 => (0x51, 0x10, false), // Q
        0x15 => (0x52, 0x13, false), // R
        0x16 => (0x53, 0x1F, false), // S
        0x17 => (0x54, 0x14, false), // T
        0x18 => (0x55, 0x16, false), // U
        0x19 => (0x56, 0x2F, false), // V
        0x1A => (0x57, 0x11, false), // W
        0x1B => (0x58, 0x2D, false), // X
        0x1C => (0x59, 0x15, false), // Y
        0x1D => (0x5A, 0x2C, false), // Z

        // Top-row digits 1..9, 0
        0x1E => (0x31, 0x02, false),
        0x1F => (0x32, 0x03, false),
        0x20 => (0x33, 0x04, false),
        0x21 => (0x34, 0x05, false),
        0x22 => (0x35, 0x06, false),
        0x23 => (0x36, 0x07, false),
        0x24 => (0x37, 0x08, false),
        0x25 => (0x38, 0x09, false),
        0x26 => (0x39, 0x0A, false),
        0x27 => (0x30, 0x0B, false),

        // Core controls & punctuation
        0x28 => (0x0D, 0x1C, false), // Enter
        0x29 => (0x1B, 0x01, false), // Escape
        0x2A => (0x08, 0x0E, false), // Backspace
        0x2B => (0x09, 0x0F, false), // Tab
        0x2C => (0x20, 0x39, false), // Space
        0x2D => (0xBD, 0x0C, false), // -
        0x2E => (0xBB, 0x0D, false), // =
        0x2F => (0xDB, 0x1A, false), // [
        0x30 => (0xDD, 0x1B, false), // ]
        0x31 => (0xDC, 0x2B, false), // \
        0x33 => (0xBA, 0x27, false), // ;
        0x34 => (0xDE, 0x28, false), // '
        0x35 => (0xC0, 0x29, false), // `
        0x36 => (0xBC, 0x33, false), // ,
        0x37 => (0xBE, 0x34, false), // .
        0x38 => (0xBF, 0x35, false), // /
        0x39 => (0x14, 0x3A, false), // CapsLock

        // Function keys F1..F12
        0x3A => (0x70, 0x3B, false),
        0x3B => (0x71, 0x3C, false),
        0x3C => (0x72, 0x3D, false),
        0x3D => (0x73, 0x3E, false),
        0x3E => (0x74, 0x3F, false),
        0x3F => (0x75, 0x40, false),
        0x40 => (0x76, 0x41, false),
        0x41 => (0x77, 0x42, false),
        0x42 => (0x78, 0x43, false),
        0x43 => (0x79, 0x44, false),
        0x44 => (0x7A, 0x57, false),
        0x45 => (0x7B, 0x58, false),

        // System & navigation cluster
        0x46 => (0x2C, 0x37, true),  // PrintScreen
        0x47 => (0x91, 0x46, false), // ScrollLock
        0x48 => (0x13, 0x00, false), // Pause
        0x49 => (0x2D, 0x52, true),  // Insert
        0x4A => (0x24, 0x47, true),  // Home
        0x4B => (0x21, 0x49, true),  // PageUp
        0x4C => (0x2E, 0x53, true),  // Delete
        0x4D => (0x23, 0x4F, true),  // End
        0x4E => (0x22, 0x51, true),  // PageDown
        0x4F => (0x27, 0x4D, true),  // Right
        0x50 => (0x25, 0x4B, true),  // Left
        0x51 => (0x28, 0x50, true),  // Down
        0x52 => (0x26, 0x48, true),  // Up

        // Numpad
        0x53 => (0x90, 0x45, true),  // NumLock
        0x54 => (0x6F, 0x35, true),  // KP /
        0x55 => (0x6A, 0x37, false), // KP *
        0x56 => (0x6D, 0x4A, false), // KP -
        0x57 => (0x6B, 0x4E, false), // KP +
        0x58 => (0x0D, 0x1C, true),  // KP Enter
        0x59 => (0x61, 0x4F, false), // KP 1
        0x5A => (0x62, 0x50, false), // KP 2
        0x5B => (0x63, 0x51, false), // KP 3
        0x5C => (0x64, 0x4B, false), // KP 4
        0x5D => (0x65, 0x4C, false), // KP 5
        0x5E => (0x66, 0x4D, false), // KP 6
        0x5F => (0x67, 0x47, false), // KP 7
        0x60 => (0x68, 0x48, false), // KP 8
        0x61 => (0x69, 0x49, false), // KP 9
        0x62 => (0x60, 0x52, false), // KP 0
        0x63 => (0x6E, 0x53, false), // KP .
        0x64 => (0xE2, 0x56, false), // IntlBackslash
        0x65 => (0x5D, 0x5D, true),  // ContextMenu

        // Modifiers
        0xE0 => (0xA2, 0x1D, false), // Left Ctrl
        0xE1 => (0xA0, 0x2A, false), // Left Shift
        0xE2 => (0xA4, 0x38, false), // Left Alt
        0xE3 => (0x5B, 0x5B, true),  // Left Win
        0xE4 => (0xA3, 0x1D, true),  // Right Ctrl
        0xE5 => (0xA1, 0x36, false), // Right Shift
        0xE6 => (0xA5, 0x38, true),  // Right Alt
        0xE7 => (0x5C, 0x5C, true),  // Right Win
        _ => return None,
    };
    Some(tuple)
}

#[cfg(target_os = "windows")]
pub fn current_cursor_shape() -> CursorShapeSync {
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, GetCursorInfo, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND,
        IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
        IDC_WAIT, LoadCursorW,
    };
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return CursorShapeSync {
                shape: CursorShapeKind::Default,
                visible: true,
                hot_x: 0,
                hot_y: 0,
            };
        }
        let visible = ci.flags == CURSOR_SHOWING;
        if !visible {
            return CursorShapeSync {
                shape: CursorShapeKind::Hidden,
                visible: false,
                hot_x: 0,
                hot_y: 0,
            };
        }
        let h = ci.hCursor;
        let matches = |id: windows::core::PCWSTR| -> bool {
            LoadCursorW(None, id).map(|c| c == h).unwrap_or(false)
        };
        let shape = if matches(IDC_ARROW) {
            CursorShapeKind::Default
        } else if matches(IDC_IBEAM) {
            CursorShapeKind::Text
        } else if matches(IDC_HAND) {
            CursorShapeKind::Pointer
        } else if matches(IDC_CROSS) {
            CursorShapeKind::Crosshair
        } else if matches(IDC_SIZEWE) {
            CursorShapeKind::EwResize
        } else if matches(IDC_SIZENS) {
            CursorShapeKind::NsResize
        } else if matches(IDC_SIZENWSE) {
            CursorShapeKind::NwseResize
        } else if matches(IDC_SIZENESW) {
            CursorShapeKind::NeswResize
        } else if matches(IDC_SIZEALL) {
            CursorShapeKind::Grabbing
        } else if matches(IDC_NO) {
            CursorShapeKind::NotAllowed
        } else if matches(IDC_WAIT) {
            CursorShapeKind::Wait
        } else if matches(IDC_APPSTARTING) {
            CursorShapeKind::Progress
        } else {
            CursorShapeKind::Default
        };
        CursorShapeSync {
            shape,
            visible: true,
            hot_x: 0,
            hot_y: 0,
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn current_cursor_shape() -> CursorShapeSync {
    CursorShapeSync::default()
}

pub fn send_key_combo(combo: &str) -> Result<String, String> {
    let _ = bind_current_thread_to_active_input_desktop();
    let norm = combo.trim().to_ascii_lowercase();
    match norm.as_str() {
        "ctrl_alt_del" | "cad" => trigger_windows_sas(),
        "task_manager" | "ctrl_shift_esc" => {
            send_key_input(0xA2, 0x1D, false, true);
            send_key_input(0xA0, 0x2A, false, true);
            send_key_input(0x1B, 0x01, false, true);
            send_key_input(0x1B, 0x01, false, false);
            send_key_input(0xA0, 0x2A, false, false);
            send_key_input(0xA2, 0x1D, false, false);
            Ok("已发送 Ctrl+Shift+Esc (任务管理器)".into())
        }
        "lock_screen" | "win_l" => {
            #[cfg(target_os = "windows")]
            unsafe {
                #[link(name = "user32")]
                unsafe extern "system" {
                    fn LockWorkStation() -> i32;
                }
                let _ = LockWorkStation();
            }
            Ok("已锁定 Windows 会话".into())
        }
        "win_d" => {
            send_key_input(0x5B, 0x5B, true, true);
            send_key_input(0x44, 0x20, false, true);
            send_key_input(0x44, 0x20, false, false);
            send_key_input(0x5B, 0x5B, true, false);
            Ok("已发送 Win+D".into())
        }
        "alt_tab" => {
            send_key_input(0xA4, 0x38, false, true);
            send_key_input(0x09, 0x0F, false, true);
            send_key_input(0x09, 0x0F, false, false);
            send_key_input(0xA4, 0x38, false, false);
            Ok("已发送 Alt+Tab".into())
        }
        "win_r" => {
            send_key_input(0x5B, 0x5B, true, true);
            send_key_input(0x52, 0x13, false, true);
            send_key_input(0x52, 0x13, false, false);
            send_key_input(0x5B, 0x5B, true, false);
            Ok("已发送 Win+R".into())
        }
        "win_e" => {
            send_key_input(0x5B, 0x5B, true, true);
            send_key_input(0x45, 0x12, false, true);
            send_key_input(0x45, 0x12, false, false);
            send_key_input(0x5B, 0x5B, true, false);
            Ok("已发送 Win+E".into())
        }
        "win_tab" => {
            send_key_input(0x5B, 0x5B, true, true);
            send_key_input(0x09, 0x0F, false, true);
            send_key_input(0x09, 0x0F, false, false);
            send_key_input(0x5B, 0x5B, true, false);
            Ok("已发送 Win+Tab".into())
        }
        "alt_f4" => {
            send_key_input(0xA4, 0x38, false, true);
            send_key_input(0x73, 0x3E, false, true);
            send_key_input(0x73, 0x3E, false, false);
            send_key_input(0xA4, 0x38, false, false);
            Ok("已发送 Alt+F4".into())
        }
        _ => Err(format!("不支持的组合键: {combo}")),
    }
}

#[cfg(target_os = "windows")]
fn trigger_windows_sas() -> Result<String, String> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{PCWSTR, s};

    if !crate::service::is_running_as_admin() {
        return Err(
            "当前被控端未以系统服务/管理员身份运行，Windows 内核禁止非系统服务调用 Ctrl+Alt+Del（请在被控端点击「安装系统服务」）".into(),
        );
    }
    let dll: Vec<u16> = "sas.dll\0".encode_utf16().collect();
    unsafe {
        let hmod = LoadLibraryW(PCWSTR(dll.as_ptr()))
            .map_err(|e| format!("无法加载 sas.dll (需安装并运行 Windows 系统服务): {e}"))?;
        let proc = GetProcAddress(hmod, s!("SendSAS"))
            .ok_or_else(|| "sas.dll 中未找到 SendSAS 入口".to_owned())?;
        let send_sas: extern "system" fn(i32) = std::mem::transmute(proc);
        send_sas(0); // FALSE = invoked by LocalSystem service
    }
    Ok("已调用 SendSAS 触发 Ctrl+Alt+Del".into())
}

#[cfg(not(target_os = "windows"))]
fn trigger_windows_sas() -> Result<String, String> {
    Err("SendSAS 仅支持 Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_usage_maps_common_keys_and_modifiers() {
        assert_eq!(hid_usage_to_win32(0x04), Some((0x41, 0x1E, false))); // A
        assert_eq!(hid_usage_to_win32(0x28), Some((0x0D, 0x1C, false))); // Enter
        assert_eq!(hid_usage_to_win32(0x4F), Some((0x27, 0x4D, true)));  // ArrowRight
        assert_eq!(hid_usage_to_win32(0xE0), Some((0xA2, 0x1D, false))); // LCtrl
        assert_eq!(hid_usage_to_win32(0xE4), Some((0xA3, 0x1D, true)));  // RCtrl
        assert_eq!(map_logical_mouse_buttons_for_win32(true, false, false), (true, false));
        assert_eq!(map_logical_mouse_buttons_for_win32(true, false, true), (false, true));
        assert_eq!(map_logical_mouse_buttons_for_win32(false, true, true), (true, false));
    }
}
