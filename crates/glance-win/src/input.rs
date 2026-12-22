use crate::abort_hook::HumanAbortMonitor;
use crate::dpi::virtual_screen_rect;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW,
    SendInput, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1,
    VK_F2, VK_F3, VK_F4, VK_F5, VK_F6, VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_HOME,
    VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
    SW_RESTORE, SetForegroundWindow, ShowWindowAsync,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaceMode {
    #[default]
    Instant,
    Natural,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

pub fn bring_to_foreground(hwnd: HWND) {
    unsafe {
        let was_minimized = IsIconic(hwnd).as_bool();
        if was_minimized {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
        let _ = SetForegroundWindow(hwnd);
        let fg = GetForegroundWindow();
        if fg != hwnd && !fg.is_invalid() {
            let fg_tid = GetWindowThreadProcessId(fg, None);
            let cur_tid = GetCurrentThreadId();
            if fg_tid != 0 && fg_tid != cur_tid {
                let attached = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                if attached {
                    let _ = AttachThreadInput(cur_tid, fg_tid, false);
                }
            }
        }
    }
}

/// Converts physical desktop pixel coordinates (x, y) to normalized [0..65535] virtual desktop space.
fn to_abs_virtual(x: i32, y: i32) -> (i32, i32) {
    let vs = virtual_screen_rect();
    let nx = (((x - vs.x) as i64 * 65535) / (vs.w.max(1) as i64)).clamp(0, 65535) as i32;
    let ny = (((y - vs.y) as i64 * 65535) / (vs.h.max(1) as i64)).clamp(0, 65535) as i32;
    (nx, ny)
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_batch(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        bail!("SendInput failed (possibly blocked by Windows UIPI / elevated target window)");
    }
    Ok(())
}

pub fn move_mouse(x: i32, y: i32) -> Result<()> {
    let (nx, ny) = to_abs_virtual(x, y);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    send_batch(&[mouse_input(nx, ny, 0, move_flags)])
}

/// Moves the mouse either instantaneously or along a smooth curved cubic/quadratic trajectory
/// (checking human abort on every step so the user can take back control immediately).
pub fn move_mouse_paced(x: i32, y: i32, pace: PaceMode) -> Result<()> {
    if pace == PaceMode::Instant {
        return move_mouse(x, y);
    }
    let mut pt = POINT::default();
    let has_start = unsafe { GetCursorPos(&mut pt) }.is_ok();
    if !has_start {
        return move_mouse(x, y);
    }
    let dx = (x - pt.x) as f64;
    let dy = (y - pt.y) as f64;
    let dist = (dx * dx + dy * dy).sqrt();
    if dist < 12.0 {
        return move_mouse(x, y);
    }

    let steps = ((dist / 70.0).ceil() as usize).clamp(7, 16);
    // Gentle perpendicular curve offset (~6% of distance, capped at 32px)
    let arc = (dist * 0.06).min(32.0);
    let perp_x = -dy / dist * arc;
    let perp_y = dx / dist * arc;
    let ctrl_x = pt.x as f64 + dx * 0.5 + perp_x;
    let ctrl_y = pt.y as f64 + dy * 0.5 + perp_y;

    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    for i in 1..=steps {
        if HumanAbortMonitor::is_aborted() {
            return Ok(());
        }
        let raw_t = i as f64 / steps as f64;
        // Smoothstep ease-in-out
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let inv = 1.0 - t;
        let px = (inv * inv * pt.x as f64 + 2.0 * inv * t * ctrl_x + t * t * x as f64).round() as i32;
        let py = (inv * inv * pt.y as f64 + 2.0 * inv * t * ctrl_y + t * t * y as f64).round() as i32;
        let (nx, ny) = to_abs_virtual(px, py);
        send_batch(&[mouse_input(nx, ny, 0, move_flags)])?;
        std::thread::sleep(std::time::Duration::from_millis(7));
    }
    Ok(())
}

pub fn click_point_paced(
    x: i32,
    y: i32,
    button: MouseButton,
    double_click: bool,
    pace: PaceMode,
) -> Result<()> {
    if pace == PaceMode::Instant {
        return click_point(x, y, button, double_click);
    }
    move_mouse_paced(x, y, PaceMode::Natural)?;
    if HumanAbortMonitor::is_aborted() {
        return Ok(());
    }
    std::thread::sleep(std::time::Duration::from_millis(22));
    click_point(x, y, button, double_click)
}

/// Types text either in one fast `SendInput` batch (`Instant`) or character-by-character with
/// realistic variable cadence (`Natural`) so React `onChange`, input masks, and autocomplete work.
pub fn type_unicode_paced(text: &str, pace: PaceMode) -> Result<()> {
    if pace == PaceMode::Instant {
        return type_unicode(text);
    }
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15 ^ (text.len() as u64);
    for ch in text.chars() {
        if HumanAbortMonitor::is_aborted() {
            return Ok(());
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        type_unicode(s)?;
        // Fast xorshift jitter (18..42ms, slightly longer after spaces/punctuation)
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let base = if ch == ' ' || ch == ',' || ch == '.' || ch == '\n' {
            34
        } else {
            18
        };
        let delay = base + (seed % 20);
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
    Ok(())
}

/// Smoothly drags with the left mouse button from `(x1, y1)` to `(x2, y2)` across interpolated steps
/// so sliders, window titlebars, and drag-and-drop targets track the motion reliably.
pub fn drag_mouse(x1: i32, y1: i32, x2: i32, y2: i32) -> Result<()> {
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let (sx, sy) = to_abs_virtual(x1, y1);
    send_batch(&[
        mouse_input(sx, sy, 0, move_flags),
        mouse_input(sx, sy, 0, MOUSEEVENTF_LEFTDOWN),
    ])?;
    let steps = 10i32;
    for i in 1..=steps {
        let px = x1 + ((x2 - x1) * i) / steps;
        let py = y1 + ((y2 - y1) * i) / steps;
        let (nx, ny) = to_abs_virtual(px, py);
        send_batch(&[mouse_input(nx, ny, 0, move_flags)])?;
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    let (ex, ey) = to_abs_virtual(x2, y2);
    send_batch(&[mouse_input(ex, ey, 0, MOUSEEVENTF_LEFTUP)])
}

pub fn click_point(x: i32, y: i32, button: MouseButton, double_click: bool) -> Result<()> {
    let (nx, ny) = to_abs_virtual(x, y);
    let (down, up) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    };
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;

    let mut batch = Vec::with_capacity(if double_click { 5 } else { 3 });
    batch.push(mouse_input(nx, ny, 0, move_flags));
    batch.push(mouse_input(nx, ny, 0, down));
    batch.push(mouse_input(nx, ny, 0, up));
    if double_click {
        batch.push(mouse_input(nx, ny, 0, down));
        batch.push(mouse_input(nx, ny, 0, up));
    }
    send_batch(&batch)
}

pub fn scroll_at(x: i32, y: i32, delta_y: i32, delta_x: i32) -> Result<()> {
    let (nx, ny) = to_abs_virtual(x, y);
    let move_flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    let mut batch = Vec::with_capacity(3);
    batch.push(mouse_input(nx, ny, 0, move_flags));
    if delta_y != 0 {
        // 120 = WHEEL_DELTA per notch
        let notches = (delta_y.clamp(-20, 20) * 120) as u32;
        batch.push(mouse_input(0, 0, notches, MOUSEEVENTF_WHEEL));
    }
    if delta_x != 0 {
        let notches = (delta_x.clamp(-20, 20) * 120) as u32;
        batch.push(mouse_input(0, 0, notches, MOUSEEVENTF_HWHEEL));
    }
    send_batch(&batch)
}

/// Types arbitrary Unicode text (including Portuguese accents and emojis) in a single batched
/// `SendInput` call so events cannot interleave.
pub fn type_unicode(text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut batch = Vec::with_capacity(units.len() * 2);
    for &u in &units {
        if u == b'\n' as u16 {
            push_vk(&mut batch, VK_RETURN, false);
            push_vk(&mut batch, VK_RETURN, true);
            continue;
        }
        if u == b'\r' as u16 {
            continue;
        }
        batch.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        batch.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    // Send in chunks of 256 events so OS input queue never overflows on long pastes
    for chunk in batch.chunks(256) {
        send_batch(chunk)?;
    }
    Ok(())
}

/// Sends a chord like `"ctrl+s"`, `"ctrl+shift+p"`, `"alt+f4"`, `"enter"`, `"escape"`.
pub fn send_hotkey(spec: &str) -> Result<()> {
    let parts: Vec<&str> = spec
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("Empty hotkey specification");
    }
    let mut vks = Vec::with_capacity(parts.len());
    for p in parts {
        vks.push(parse_vk(p)?);
    }

    let mut batch = Vec::with_capacity(vks.len() * 2);
    for &vk in &vks {
        push_vk(&mut batch, vk, false);
    }
    for &vk in vks.iter().rev() {
        push_vk(&mut batch, vk, true);
    }
    send_batch(&batch)
}

fn push_vk(batch: &mut Vec<INPUT>, vk: VIRTUAL_KEY, key_up: bool) {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) } as u16;
    // Keep wVk active (do NOT set KEYEVENTF_SCANCODE, which causes Windows to ignore wVk and breaks Win+R / shell chords)
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended_vk(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    batch.push(INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    });
}

fn is_extended_vk(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_INSERT
            | VK_DELETE
            | VK_LWIN
    )
}

fn parse_vk(token: &str) -> Result<VIRTUAL_KEY> {
    let lower = token.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "ctrl" | "control" => VK_CONTROL,
        "alt" | "menu" => VK_MENU,
        "shift" => VK_SHIFT,
        "win" | "meta" | "super" => VK_LWIN,
        "enter" | "return" => VK_RETURN,
        "esc" | "escape" => VK_ESCAPE,
        "tab" => VK_TAB,
        "space" => VK_SPACE,
        "backspace" | "bs" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        s if s.len() == 1 => {
            let b = s.as_bytes()[0].to_ascii_uppercase();
            if b.is_ascii_alphanumeric() {
                VIRTUAL_KEY(b as u16)
            } else {
                bail!("Unsupported key token: '{token}'");
            }
        }
        _ => bail!("Unknown key token: '{token}'"),
    };
    Ok(vk)
}
