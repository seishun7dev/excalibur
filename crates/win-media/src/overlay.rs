//! The sharer's bar (app, overlay.rs): what gpui's window does not do by itself.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, MA_NOACTIVATE, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WM_MOUSEACTIVATE,
};

/// No capture shows the window, and a click on it does not make it the active one.
pub fn prepare(window: isize) {
    let window = HWND(window as _);
    // SAFETY: a window of this thread. `answer` needs no data and stays for the whole run.
    unsafe {
        if let Err(e) = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) {
            eprintln!("overlay: viewers see the bar: {e}");
        }
        if !SetWindowSubclass(window, Some(answer), 1, 0).as_bool() {
            eprintln!("overlay: a click takes the keyboard");
        }
    }
}

unsafe extern "system" fn answer(window: HWND, message: u32, w: WPARAM, l: LPARAM, _: usize, _: usize) -> LRESULT {
    if message == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize); // gpui says "activate"
    }
    // SAFETY: the message as it came.
    unsafe { DefSubclassProc(window, message, w, l) }
}

/// The screen with the mouse, and where the mouse is on it: 0 to 1, from the left and the top.
pub fn mouse() -> Option<(isize, f32, f32)> {
    let mut at = POINT::default();
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: both structs live here; the size is set.
    let monitor = unsafe {
        GetCursorPos(&mut at).ok()?;
        let monitor = MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info).ok().ok()?;
        monitor
    };
    let all = info.rcMonitor;
    let part = |at: i32, from: i32, to: i32| (at - from) as f32 / (to - from).max(1) as f32;
    Some((monitor.0 as isize, part(at.x, all.left, all.right), part(at.y, all.top, all.bottom)))
}
