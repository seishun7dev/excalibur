// The share picker's list of windows, and a small picture of a display or window (GDI).
// Windows only.

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PWSTR, w};

use crate::capture::Target;

/// A window that can be shared.
pub struct Window {
    pub handle: isize,
    pub title: String,
    /// The program's file name, without ".exe".
    pub app: String,
}

/// The normal windows on screen, front first. This app's own are left out.
pub fn windows() -> Vec<Window> {
    unsafe extern "system" fn add(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the Vec below, alive during EnumWindows.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(window) };
        true.into()
    }
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `all`.
    unsafe { EnumWindows(Some(add), LPARAM(&mut all as *mut _ as isize)) }.ok();
    // SAFETY: plain queries; a window that closed meanwhile only fails them.
    all.into_iter().filter_map(|window| unsafe { describe(window) }).collect()
}

unsafe fn describe(window: HWND) -> Option<Window> {
    unsafe {
        let tool = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        if !IsWindowVisible(window).as_bool() || IsIconic(window).as_bool() || tool {
            return None;
        }
        // "Cloaked": visible by name only (another desktop, a sleeping Store app).
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(window, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).ok();
        let (width, height) = size(window)?;
        if cloaked != 0 || width < 100 || height < 100 {
            return None;
        }
        let mut text = [0u16; 256];
        let length = GetWindowTextW(window, &mut text) as usize;
        let title = String::from_utf16_lossy(&text[..length]);
        let process = process(window.0 as isize);
        if title.is_empty() || process == std::process::id() {
            return None;
        }
        Some(Window { handle: window.0 as isize, title, app: program(process).unwrap_or_default() })
    }
}

/// The process that drives a window. A Store app's window belongs to a Windows process, with the
/// app's own window inside.
pub fn process(window: isize) -> u32 {
    let window = HWND(window as _);
    let mut process = 0;
    // SAFETY: plain queries; they fail for a window that is gone.
    unsafe {
        let inner = FindWindowExW(Some(window), None, w!("Windows.UI.Core.CoreWindow"), None);
        GetWindowThreadProcessId(inner.unwrap_or(window), Some(&mut process));
    }
    process
}

unsafe fn size(window: HWND) -> Option<(i32, i32)> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(window, &mut r) }.ok()?;
    Some((r.right - r.left, r.bottom - r.top))
}

unsafe fn program(process: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let mut path = [0u16; 512];
        let mut length = path.len() as u32;
        let found = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
        CloseHandle(handle).ok();
        found.ok()?;
        let path = String::from_utf16_lossy(&path[..length as usize]);
        let file = path.rsplit('\\').next()?;
        Some(file.strip_suffix(".exe").unwrap_or(file).to_string())
    }
}

/// A picture in memory that GDI draws into. Freed on drop.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    before: HGDIOBJ,
}

impl Canvas {
    unsafe fn new(screen: HDC, width: i32, height: i32) -> Canvas {
        unsafe {
            let dc = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            Canvas { dc, bitmap, before: SelectObject(dc, bitmap.into()) }
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: our own objects.
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// What `target` shows now, as BGRA pixels of at most `limit`: width, height, pixels.
pub fn picture(target: Target, limit: (u32, u32)) -> Option<(u32, u32, Vec<u8>)> {
    // SAFETY: GDI calls on our own objects and on the screen, which is given back.
    unsafe {
        let screen = GetDC(None);
        let out = draw(screen, target, limit);
        ReleaseDC(None, screen);
        out
    }
}

unsafe fn draw(screen: HDC, target: Target, limit: (u32, u32)) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let window_canvas;
        let (from, x, y, width, height) = match target {
            Target::Display(handle) => {
                let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                GetMonitorInfoW(HMONITOR(handle as _), &mut info).ok().ok()?;
                let r = info.rcMonitor;
                (screen, r.left, r.top, r.right - r.left, r.bottom - r.top)
            }
            Target::Window(handle) => {
                let window = HWND(handle as _);
                // A window that does not answer would hold this call.
                if IsHungAppWindow(window).as_bool() {
                    return None;
                }
                let (width, height) = size(window)?;
                window_canvas = Canvas::new(screen, width, height);
                // 2 (PW_RENDERFULLCONTENT): also windows that the GPU draws, and covered ones.
                PrintWindow(window, window_canvas.dc, PRINT_WINDOW_FLAGS(2)).ok().ok()?;
                (window_canvas.dc, 0, 0, width, height)
            }
        };
        if width <= 0 || height <= 0 {
            return None;
        }
        let scale = (limit.0 as f32 / width as f32).min(limit.1 as f32 / height as f32).min(1.0);
        let (w, h) = (((width as f32 * scale) as i32).max(1), ((height as f32 * scale) as i32).max(1));
        let small = Canvas::new(screen, w, h);
        SetStretchBltMode(small.dc, HALFTONE); // smooth
        StretchBlt(small.dc, 0, 0, w, h, Some(from), x, y, width, height, SRCCOPY).ok().ok()?;
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // negative: top row first
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let rows = GetDIBits(small.dc, small.bitmap, 0, h as u32, Some(pixels.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        if rows == 0 {
            return None;
        }
        pixels.chunks_exact_mut(4).for_each(|p| p[3] = 255); // GDI leaves alpha at 0
        Some((w as u32, h as u32, pixels))
    }
}
