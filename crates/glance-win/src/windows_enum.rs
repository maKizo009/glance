use compact_str::CompactString;
use glance_core::{Rect, WindowInfo, check_hard_denylist};
use rustc_hash::FxHashMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{CloseHandle, FALSE, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PWSTR};

struct WindowIdTable {
    map: FxHashMap<isize, CompactString>,
    next: u32,
}

static WIN_IDS: OnceLock<Mutex<WindowIdTable>> = OnceLock::new();

fn stable_window_id(hwnd: isize) -> CompactString {
    let lock = WIN_IDS.get_or_init(|| {
        Mutex::new(WindowIdTable {
            map: FxHashMap::default(),
            next: 1,
        })
    });
    let mut table = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = table.map.get(&hwnd) {
        return existing.clone();
    }
    let id = CompactString::from(format!("w{}", table.next));
    table.next = table.next.saturating_add(1);
    table.map.insert(hwnd, id.clone());
    id
}

/// Checks whether the current process is running with Administrator elevation.
pub fn is_self_elevated() -> bool {
    static SELF_ELEVATED: OnceLock<bool> = OnceLock::new();
    *SELF_ELEVATED.get_or_init(|| unsafe {
        let proc = GetCurrentProcess();
        query_handle_elevated(proc).unwrap_or(false)
    })
}

/// Checks whether a target process ID is running elevated (Administrator / High+ integrity).
pub fn is_process_elevated(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            // If PROCESS_QUERY_LIMITED_INFORMATION fails with access denied, treat as elevated/protected.
            return true;
        };
        let elevated = query_handle_elevated(handle).unwrap_or(true);
        let _ = CloseHandle(handle);
        elevated
    }
}

unsafe fn query_handle_elevated(proc_handle: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) }.is_err() {
        return None;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    let res = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    res.ok().map(|_| elevation.TokenIsElevated != 0)
}

pub fn get_process_name(pid: u32) -> CompactString {
    if pid == 0 {
        return CompactString::const_new("unknown");
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return CompactString::const_new("protected");
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return CompactString::const_new("unknown");
        }
        let full = OsString::from_wide(&buf[..len as usize]);
        let name = std::path::Path::new(&full)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        CompactString::new(name)
    }
}

pub fn get_window_rect(hwnd: HWND) -> Rect {
    unsafe {
        let mut rect = RECT::default();
        let dwm_ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok();
        if !dwm_ok && GetWindowRect(hwnd, &mut rect).is_err() {
            return Rect::default();
        }
        Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom)
    }
}

pub fn get_window_title(hwnd: HWND) -> CompactString {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return CompactString::default();
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return CompactString::default();
        }
        CompactString::from(String::from_utf16_lossy(&buf[..copied as usize]))
    }
}

pub fn get_window_class(hwnd: HWND) -> CompactString {
    unsafe {
        let mut buf = [0u16; 256];
        let len = GetClassNameW(hwnd, &mut buf);
        if len <= 0 {
            return CompactString::default();
        }
        CompactString::from(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
        {
            cloaked != 0
        } else {
            false
        }
    }
}

pub fn inspect_hwnd(hwnd: HWND) -> Option<WindowInfo> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let fg = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let title = get_window_title(hwnd);
        let class_name = get_window_class(hwnd);
        let process_name = get_process_name(pid);
        let rect = get_window_rect(hwnd);
        let is_elevated = is_process_elevated(pid);
        let deny = check_hard_denylist(&process_name, &title, &class_name);

        Some(WindowInfo {
            id: stable_window_id(hwnd.0 as isize),
            hwnd: hwnd.0 as isize,
            title,
            process_name,
            class_name,
            pid,
            rect,
            is_focused: hwnd == fg,
            is_minimized: IsIconic(hwnd).as_bool(),
            is_elevated,
            is_blocked: deny.is_some(),
            block_reason: deny.map(|r| CompactString::const_new(r.message())),
        })
    }
}

/// Lists all visible, non-cloaked top-level user windows.
pub fn list_windows() -> Vec<WindowInfo> {
    struct EnumCtx {
        fg: HWND,
        out: Vec<WindowInfo>,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            if is_cloaked(hwnd) {
                return BOOL(1);
            }
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && (ex_style & WS_EX_APPWINDOW.0) == 0 {
                return BOOL(1);
            }
            let title = get_window_title(hwnd);
            if title.trim().is_empty() {
                return BOOL(1);
            }
            let rect = get_window_rect(hwnd);
            let minimized = IsIconic(hwnd).as_bool();
            if !minimized && (rect.w < 32 || rect.h < 32) {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let process_name = get_process_name(pid);
            let class_name = get_window_class(hwnd);
            if class_name == "Progman" || class_name == "WorkerW" {
                return BOOL(1);
            }
            let is_elevated = is_process_elevated(pid);
            let deny = check_hard_denylist(&process_name, &title, &class_name);

            ctx.out.push(WindowInfo {
                id: stable_window_id(hwnd.0 as isize),
                hwnd: hwnd.0 as isize,
                title,
                process_name,
                class_name,
                pid,
                rect,
                is_focused: hwnd == ctx.fg,
                is_minimized: minimized,
                is_elevated,
                is_blocked: deny.is_some(),
                block_reason: deny.map(|r| CompactString::const_new(r.message())),
            });
            BOOL(1)
        }
    }

    let mut ctx = EnumCtx {
        fg: unsafe { GetForegroundWindow() },
        out: Vec::with_capacity(32),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    // Put focused window first for agent convenience
    ctx.out.sort_by(|a, b| b.is_focused.cmp(&a.is_focused));
    let _ = FALSE;
    ctx.out
}

/// Resolves a window selector (`"w1"`, `"focused"`, or fuzzy title/process substring) to a WindowInfo.
pub fn resolve_window(selector: Option<&str>) -> Option<WindowInfo> {
    let windows = list_windows();
    let sel = selector.map(str::trim).filter(|s| !s.is_empty());
    match sel {
        None | Some("focused") | Some("active") => windows
            .iter()
            .find(|w| w.is_focused)
            .or_else(|| windows.first())
            .cloned(),
        Some(q) => {
            // Exact ID match first (w1, w2...)
            if let Some(w) = windows.iter().find(|w| w.id.eq_ignore_ascii_case(q)) {
                return Some(w.clone());
            }
            // Exact HWND match
            if let Ok(hwnd_val) = q.parse::<isize>()
                && let Some(w) = windows.iter().find(|w| w.hwnd == hwnd_val)
            {
                return Some(w.clone());
            }
            // Substring match on title or process name
            let ql = q.to_ascii_lowercase();
            windows
                .into_iter()
                .find(|w| {
                    w.title.to_ascii_lowercase().contains(&ql)
                        || w.process_name.to_ascii_lowercase().contains(&ql)
                })
        }
    }
}
