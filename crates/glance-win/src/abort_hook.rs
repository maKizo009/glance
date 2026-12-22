use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::thread;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, LLMHF_INJECTED,
    LLKHF_INJECTED, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEMOVE,
    WM_RBUTTONDOWN, WM_SYSKEYDOWN,
};

static ARMED: AtomicBool = AtomicBool::new(false);
static ABORTED: AtomicBool = AtomicBool::new(false);
static HOOK_STARTED: Once = Once::new();

/// Monitors real human mouse/keyboard activity via low-level hooks (`WH_MOUSE_LL` / `WH_KEYBOARD_LL`)
/// to immediately abort running agent action batches ("move mouse or press a key to stop").
/// Callbacks perform ONLY a single atomic check/store so OS input latency is never impacted.
pub struct HumanAbortMonitor;

impl HumanAbortMonitor {
    pub fn ensure_started() {
        HOOK_STARTED.call_once(|| {
            let _ = thread::Builder::new()
                .name("glance-abort-hook".into())
                .spawn(|| unsafe {
                    let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0).ok();
                    let kbd_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), None, 0).ok();

                    if mouse_hook.is_none() && kbd_hook.is_none() {
                        tracing::warn!("Could not install low-level human abort hooks");
                        return;
                    }

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    if let Some(h) = mouse_hook {
                        let _ = UnhookWindowsHookEx(h);
                    }
                    if let Some(h) = kbd_hook {
                        let _ = UnhookWindowsHookEx(h);
                    }
                });
        });
    }

    pub fn arm() -> AbortGuard {
        Self::ensure_started();
        ABORTED.store(false, Ordering::Release);
        ARMED.store(true, Ordering::Release);
        AbortGuard
    }

    #[inline]
    pub fn is_aborted() -> bool {
        ABORTED.load(Ordering::Acquire)
    }

    #[inline]
    pub fn clear() {
        ABORTED.store(false, Ordering::Release);
    }
}

pub struct AbortGuard;

impl Drop for AbortGuard {
    fn drop(&mut self) {
        ARMED.store(false, Ordering::Release);
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && ARMED.load(Ordering::Relaxed) {
        let msg = wparam.0 as u32;
        if msg == WM_MOUSEMOVE
            || msg == WM_LBUTTONDOWN
            || msg == WM_RBUTTONDOWN
            || msg == WM_MBUTTONDOWN
        {
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            // Only real physical user input (not our SendInput calls) triggers abort
            if (info.flags & LLMHF_INJECTED) == 0 {
                ABORTED.store(true, Ordering::Release);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && ARMED.load(Ordering::Relaxed) {
        let msg = wparam.0 as u32;
        if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if (info.flags.0 & LLKHF_INJECTED.0) == 0 {
                ABORTED.store(true, Ordering::Release);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
