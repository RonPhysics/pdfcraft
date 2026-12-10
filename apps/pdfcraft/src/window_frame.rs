//! Keeps the custom (integrated) title bar's undecorated window truly borderless on Windows
//! (#8845, #8793, #9040).
//!
//! winit 0.30 gives an undecorated window the `WS_CAPTION | WS_BORDER` styles and hides the
//! non-client area by spreading the client rect over it (`WM_NCCALCSIZE`). On some systems the
//! desktop compositor still reserves that frame for the window surface: the content is drawn
//! offset by the caption and border, leaving a black bar at the top, while the pointer keeps the
//! un-offset client coordinates, so a click lands above the control that is drawn under it.
//!
//! PhotoCraft (storytold/photocraft#2401, #2246), VectorCraft, FigCraft and DesignCraft fixed the
//! same symptom the same way: strip `WS_CAPTION`/`WS_BORDER` and have Windows recalculate the
//! frame. winit puts the styles back whenever it changes the window flags (maximize, restore,
//! ...), so the guard runs every frame; once they are gone it only reads the style.
//!
//! The Windows calls go through safe `winsafe` wrappers; the workspace forbids `unsafe`, and
//! winsafe cannot wrap a raw handle without it, so the window is found among the UI thread's
//! windows by its handle, as `window_placement` does.

use std::sync::Weak;

use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winsafe::{HWND, HwndPlace, POINT, RECT, SIZE, co};

/// A guard that keeps `window` and any detached peer document windows on the UI thread borderless
/// and keeps maximized bounds within the monitor work area (above the taskbar); call it once per
/// frame on the UI thread while the integrated title bar is active. `None` when the window's handle
/// is not a Win32 one.
pub(super) fn guard(window: &std::sync::Arc<winit::window::Window>, apply_now: bool) -> Option<Box<dyn FnMut()>> {
    let RawWindowHandle::Win32(raw) = window.window_handle().ok()?.as_raw() else { return None };
    let target = raw.hwnd.get();
    let root: Weak<winit::window::Window> = std::sync::Arc::downgrade(window);
    let mut root_class = String::from("Window Class");
    let _ = winsafe::EnumThreadWindows(winsafe::GetCurrentThreadId(), |hwnd| {
        if hwnd.ptr() as isize == target
            && let Ok(name) = hwnd.GetClassName()
            && !name.is_empty()
        {
            root_class = name;
            return false;
        }
        true
    });
    let guard = move || {
        // The window is gone once the app is closing.
        let Some(window) = root.upgrade() else {
            return;
        };
        let root_fullscreen = window.fullscreen().is_some();
        let _ = winsafe::EnumThreadWindows(winsafe::GetCurrentThreadId(), |hwnd| {
            if hwnd.ptr() as isize == target {
                enforce(&hwnd, root_fullscreen);
            } else if is_peer_document_window(&hwnd, &root_class) {
                enforce(&hwnd, false);
            }
            true
        });
    };
    if apply_now {
        guard();
    }
    Some(Box::new(guard))
}

/// Whether `hwnd` is a detached PdfCraft document window (a top-level resizable winit window
/// sharing `root_class` with a maximize button). Native dialogs use different classes, tool/popup
/// windows lack `WS_MAXIMIZEBOX`, and fullscreen winit windows clear `WS_OVERLAPPEDWINDOW` (both
/// `WS_THICKFRAME` and `WS_MAXIMIZEBOX`), so they are skipped automatically.
fn is_peer_document_window(hwnd: &HWND, root_class: &str) -> bool {
    if hwnd.GetParent().is_ok() {
        return false;
    }
    if hwnd.GetClassName().ok().as_deref() != Some(root_class) {
        return false;
    }
    is_peer_document_style(hwnd.style())
}

/// Pure style predicate for [`is_peer_document_window`].
fn is_peer_document_style(style: co::WS) -> bool {
    !style.has(co::WS::CHILD) && style.has(co::WS::THICKFRAME) && style.has(co::WS::MAXIMIZEBOX)
}

/// Removes `WS_CAPTION`/`WS_BORDER` and keeps a maximized (non-fullscreen, non-minimized)
/// borderless window inside its monitor's work area (`rcWork`), so stripping `WS_CAPTION` does
/// not make Windows expand a maximized window over the taskbar. A no-op once styles are stripped
/// and bounds already match `rcWork`, so it is cheap to call every frame.
fn enforce(hwnd: &HWND, fullscreen: bool) {
    let style = hwnd.style();
    let without = borderless(style);
    let style_changed = without.raw() != style.raw();
    if style_changed {
        hwnd.set_style(without);
    }
    let work_bounds = (!fullscreen && !hwnd.IsIconic() && hwnd.IsZoomed())
        .then(|| {
            let monitor = hwnd.MonitorFromWindow(co::MONITOR::DEFAULTTONEAREST).GetMonitorInfo().ok()?;
            let current = hwnd.GetWindowRect().ok()?;
            maximized_work_bounds(current, monitor.rcWork)
        })
        .flatten();
    if let Some((pos, size)) = work_bounds {
        let _ = hwnd.SetWindowPos(HwndPlace::None, pos, size, co::SWP::NOZORDER | co::SWP::NOACTIVATE | co::SWP::FRAMECHANGED);
    } else if style_changed {
        let _ = hwnd.SetWindowPos(
            HwndPlace::None,
            POINT::new(),
            SIZE::new(),
            co::SWP::FRAMECHANGED | co::SWP::NOMOVE | co::SWP::NOSIZE | co::SWP::NOZORDER | co::SWP::NOACTIVATE,
        );
    }
}

/// Target position and size to clamp a maximized borderless window from `current` into `work`.
/// Returns `None` when `work` is empty or `current` already matches `work`.
fn maximized_work_bounds(current: RECT, work: RECT) -> Option<(POINT, SIZE)> {
    let width = work.right.saturating_sub(work.left);
    let height = work.bottom.saturating_sub(work.top);
    if width <= 0 || height <= 0 {
        return None;
    }
    if current.left == work.left && current.top == work.top && current.right == work.right && current.bottom == work.bottom {
        return None;
    }
    Some((POINT { x: work.left, y: work.top }, SIZE { cx: width, cy: height }))
}

/// `style` without the OS title bar and frame (`WS_CAPTION`, which already includes `WS_BORDER`).
/// The sizing border (`WS_THICKFRAME`) stays, so edge resizing and Aero snap keep working.
fn borderless(style: co::WS) -> co::WS {
    style & !(co::WS::CAPTION | co::WS::BORDER)
}

#[cfg(test)]
mod tests {
    use super::{borderless, is_peer_document_style, maximized_work_bounds};
    use winsafe::{RECT, co};

    #[test]
    fn the_borderless_style_drops_the_caption_and_border_only() {
        // `WS_CAPTION` is 0x00c0_0000 and already contains `WS_BORDER` (0x0080_0000).
        let decorated = co::WS::CAPTION | co::WS::BORDER | co::WS::SYSMENU | co::WS::THICKFRAME | co::WS::MAXIMIZEBOX | co::WS::MINIMIZEBOX;
        let bare = borderless(decorated);
        assert!(!bare.has(co::WS::CAPTION), "caption gone");
        assert!(!bare.has(co::WS::BORDER), "border gone");
        assert!(bare.has(co::WS::THICKFRAME), "edge resizing kept");
        assert!(bare.has(co::WS::MAXIMIZEBOX) && bare.has(co::WS::SYSMENU), "window buttons kept");
        // Already borderless: unchanged, so the per-frame call does nothing.
        assert_eq!(bare.raw(), borderless(bare).raw());
    }

    #[test]
    fn peer_document_style_matches_document_windows_and_skips_popups_and_fullscreen() {
        let initial_peer = co::WS::CAPTION | co::WS::BORDER | co::WS::SYSMENU | co::WS::THICKFRAME | co::WS::MAXIMIZEBOX | co::WS::MINIMIZEBOX;
        assert!(is_peer_document_style(initial_peer));
        assert!(is_peer_document_style(borderless(initial_peer)), "already-stripped peer keeps matching");
        // Floating tool/palette windows have no maximize button.
        let tool_palette = co::WS::CAPTION | co::WS::BORDER | co::WS::THICKFRAME;
        assert!(!is_peer_document_style(tool_palette));
        // Fullscreen winit windows clear WS_OVERLAPPEDWINDOW (no THICKFRAME or MAXIMIZEBOX).
        let fullscreen = co::WS::VISIBLE | co::WS::CLIPSIBLINGS;
        assert!(!is_peer_document_style(fullscreen));
        // Child windows are never touched.
        assert!(!is_peer_document_style(initial_peer | co::WS::CHILD));
    }

    #[test]
    fn maximized_borderless_window_is_clamped_to_work_area() {
        let coords = |current: RECT, work: RECT| maximized_work_bounds(current, work).map(|(p, s)| (p.x, p.y, s.cx, s.cy));
        let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1032 };
        assert_eq!(coords(monitor, work), Some((0, 0, 1920, 1032)));
        // Once clamped to `work`, later frames do nothing.
        assert_eq!(coords(work, work), None);
        // Secondary monitor with left-side taskbar offset.
        let secondary_full = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let secondary_work = RECT { left: 1980, top: 0, right: 3840, bottom: 1080 };
        assert_eq!(coords(secondary_full, secondary_work), Some((1980, 0, 1860, 1080)));
    }
}
