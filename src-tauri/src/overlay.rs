//! The click-through drawing layer over the whole screen, the floating pill above it,
//! and positioning helpers for the dedicated app window.

use crate::{cli_bridge::Shape, control};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::c_void,
    sync::atomic::{AtomicIsize, Ordering::Relaxed},
};
use tauri::{AppHandle, Emitter, Manager};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, POINT, RECT},
        Graphics::{
            Dwm::{DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute},
            Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow},
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::w,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PillPosition {
    #[default]
    BottomCenter,
    TopCenter,
    Custom,
}

// Kept here because asking Tauri for a handle waits for the main thread, which may be waiting for a lock we hold.
static PILL: AtomicIsize = AtomicIsize::new(0);
static OVERLAY: AtomicIsize = AtomicIsize::new(0);

fn window(which: &AtomicIsize) -> HWND {
    HWND(which.load(Relaxed) as *mut c_void)
}

fn clear_click_through(hwnd: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let cleared = style & !(WS_EX_TRANSPARENT.0 as isize) & !(WS_EX_LAYERED.0 as isize);
        if cleared != style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cleared);
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        }
    }
}

/// Finishes both floating windows at startup. After this only Win32 calls may show, hide or restyle them:
/// Tauri's own would undo these styles, and its `show` takes keyboard focus, which could turn a stray Enter into a yes.
///
/// Important: the pill must NOT keep WS_EX_LAYERED statically at rest (only while `pill_aside` briefly passes a
/// click behind it), because combining WS_EX_LAYERED without SetLayeredWindowAttributes breaks hit-testing in WebView2.
pub fn prepare(
    app: &AppHandle,
    position: PillPosition,
    custom_x: Option<i32>,
    custom_y: Option<i32>,
    show_on_start: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let pill = app.get_webview_window("pill").ok_or("no pill window")?;
    let overlay = app.get_webview_window("overlay").ok_or("no overlay window")?;
    PILL.store(pill.hwnd()?.0 as isize, Relaxed);
    OVERLAY.store(overlay.hwnd()?.0 as isize, Relaxed);

    position_pill(position, custom_x, custom_y);
    pill.show()?;
    // Alt+Tab reads the styles when a window appears, so take the pill away while they change. If it were on that
    // list, the agent switching apps would land on it and pause itself.
    let _ = unsafe { ShowWindow(window(&PILL), SW_HIDE) };

    for (which, extra, strip) in [
        (&PILL, WS_EX_TOOLWINDOW, WS_EX_APPWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE),
        (&OVERLAY, WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, WS_EX_APPWINDOW),
    ] {
        let hwnd = window(which);
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & !(strip.0 as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | extra.0 as isize);
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            // Windows 11 would otherwise draw its own border and corners around the transparent parts. Windows 10 has neither.
            for (attribute, value) in [(DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND.0 as u32), (DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE)] {
                let _ = DwmSetWindowAttribute(hwnd, attribute, (&raw const value).cast(), 4);
            }
            // Without this the taskbar thinks a full-screen app is running and drops behind other windows.
            SetPropW(hwnd, w!("NonRudeHWND"), Some(HANDLE(1 as *mut c_void)))?;
        }
    }

    if show_on_start {
        show_pill();
    }
    Ok(())
}

/// Moves the floating pill to a preset position (or clamped custom coordinates).
pub fn position_pill(position: PillPosition, custom_x: Option<i32>, custom_y: Option<i32>) {
    let pill = window(&PILL);
    if pill.0.is_null() {
        return;
    }
    let work = work_area();
    unsafe {
        let mut at = RECT::default();
        if GetWindowRect(pill, &mut at).is_err() {
            return;
        }
        let width = (at.right - at.left).max(1);
        let height = (at.bottom - at.top).max(1);
        let margin = ((work.bottom - work.top) / 40).max(12);
        let (left, top) = match position {
            PillPosition::TopCenter => ((work.left + work.right - width) / 2, work.top + margin),
            PillPosition::Custom => match (custom_x, custom_y) {
                (Some(x), Some(y)) => (
                    x.clamp(work.left, (work.right - width).max(work.left)),
                    y.clamp(work.top, (work.bottom - height).max(work.top)),
                ),
                _ => ((work.left + work.right - width) / 2, work.bottom - height - margin),
            },
            PillPosition::BottomCenter => ((work.left + work.right - width) / 2, work.bottom - height - margin),
        };
        let _ = SetWindowPos(pill, None, left, top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Returns the pill's current top-left screen coordinates so dragged positions can be saved.
pub fn pill_coords() -> Option<(i32, i32)> {
    let pill = window(&PILL);
    if pill.0.is_null() {
        return None;
    }
    let mut at = RECT::default();
    unsafe { GetWindowRect(pill, &mut at).ok().map(|()| (at.left, at.top)) }
}

/// Opens and focuses the dedicated Skydive RE desktop window.
pub fn show_app(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.unminimize();
        let _ = main.show();
        let _ = main.set_focus();
    }
}

/// Shows an empty layer. It is there only during a task, so that nothing extra sits on the screen otherwise.
pub fn open(app: &AppHandle) {
    clear(app);
    cover_screen(SWP_SHOWWINDOW);
}

/// Spreads the overlay over the primary monitor, above every app and right below the pill.
fn cover_screen(also: SET_WINDOW_POS_FLAGS) {
    let (w, h) = control::screen();
    unsafe {
        let _ = SetWindowPos(window(&PILL), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        let _ = SetWindowPos(window(&OVERLAY), Some(window(&PILL)), 0, 0, w, h, SWP_NOACTIVATE | also);
    }
}

/// Takes every drawing off the screen at once.
pub fn close(app: &AppHandle) {
    let _ = unsafe { ShowWindowAsync(window(&OVERLAY), SW_HIDE) };
    clear(app);
}

pub fn clear(app: &AppHandle) {
    let _ = app.emit_to("overlay", "clear", ());
}

/// Draws around or at a rectangle in physical pixels. Unless it is to `stay`, it fades from the screen by itself.
pub fn draw(app: &AppHandle, shape: Shape, [x, y, w, h]: [i32; 4], label: &str, stay: bool) {
    cover_screen(SET_WINDOW_POS_FLAGS(0)); // again, because a menu that opened since is above it
    let drawing = json!({ "shape": shape, "x": x, "y": y, "w": w, "h": h, "label": label, "stay": stay });
    let _ = app.emit_to("overlay", "draw", drawing);
}

/// Brings up the pill without taking keyboard focus. Does not wait, so it is safe while holding a lock.
pub fn show_pill() {
    let pill = window(&PILL);
    if pill.0.is_null() {
        return;
    }
    clear_click_through(pill);
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(pill, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
}

pub fn hide_pill(app: &AppHandle) {
    let pill = window(&PILL);
    if pill.0.is_null() {
        return;
    }
    control::give_back_focus();
    let _ = unsafe { ShowWindowAsync(pill, SW_HIDE) };
    let _ = app.emit_to("pill", "hidden", ());
}

pub fn is_pill_visible() -> bool {
    let pill = window(&PILL);
    !pill.0.is_null() && unsafe { IsWindowVisible(pill).as_bool() }
}

pub fn summon_pill(app: &AppHandle) {
    show_pill();
    let _ = app.get_webview_window("pill").map(|pill| pill.set_focus());
}

pub fn toggle_pill(app: &AppHandle) {
    if is_pill_visible() && control::focus_is_ours() {
        hide_pill(app);
    } else {
        summon_pill(app);
    }
}

/// Fits the pill to the height of its content in CSS pixels. Grows upward from its bottom edge (or downward if pinned to top).
/// Not async like the other commands, because those can overtake each other and the last height has to win.
#[tauri::command]
pub fn fit_pill(height: f64) {
    if !height.is_finite() || height <= 0.0 {
        return;
    }
    let (pill, mut at) = (window(&PILL), RECT::default());
    if pill.0.is_null() {
        return;
    }
    unsafe {
        let dpi = GetDpiForWindow(pill).max(96);
        let h = (height * f64::from(dpi) / 96.0).ceil().clamp(48.0, 520.0) as i32;
        if GetWindowRect(pill, &mut at).is_ok() {
            let work = work_area();
            let width = (at.right - at.left).max(1);
            let left = at.left.clamp(work.left, (work.right - width).max(work.left));
            // Keep top edge anchored when near the top of the screen; otherwise grow upward from bottom edge.
            let near_top = at.top - work.top < work.bottom - at.bottom;
            let top = if near_top {
                at.top.clamp(work.top, (work.bottom - h).max(work.top))
            } else {
                (at.bottom - h).clamp(work.top, (work.bottom - h).max(work.top))
            };
            let _ = SetWindowPos(pill, None, left, top, width, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

/// The part of the pill's monitor that the taskbar leaves free.
fn work_area() -> RECT {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetMonitorInfoW(MonitorFromWindow(window(&PILL), MONITOR_DEFAULTTONEAREST), &mut info) };
    info.rcWork
}

/// Runs `act` with the pill out of the way if it covers any of `points`. Claude cannot see the pill, so it may well aim through it.
/// Uses a Drop guard so even a panic can never leave the pill stuck click-through.
pub fn pill_aside<T>(points: &[POINT], act: impl FnOnce() -> T) -> T {
    let (pill, mut r) = (window(&PILL), RECT::default());
    let covers = |at: &POINT| unsafe {
        IsWindowVisible(pill).as_bool()
            && GetWindowRect(pill, &mut r).is_ok()
            && (r.left..r.right).contains(&at.x)
            && (r.top..r.bottom).contains(&at.y)
    };
    if pill.0.is_null() || !points.iter().any(covers) {
        return act();
    }
    struct RestoreStyle {
        hwnd: HWND,
        restore: isize,
    }
    impl Drop for RestoreStyle {
        fn drop(&mut self) {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, self.restore);
                let _ = SetWindowPos(self.hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            }
        }
    }
    let original = unsafe { GetWindowLongPtrW(pill, GWL_EXSTYLE) };
    let restore = original & !(WS_EX_TRANSPARENT.0 as isize) & !(WS_EX_LAYERED.0 as isize);
    let click_through = original | (WS_EX_LAYERED.0 as isize) | (WS_EX_TRANSPARENT.0 as isize);
    let _guard = RestoreStyle { hwnd: pill, restore };
    unsafe {
        SetWindowLongPtrW(pill, GWL_EXSTYLE, click_through);
        let _ = SetWindowPos(pill, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    }
    act()
}
