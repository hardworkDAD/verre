//! Native Windows helpers for Verre's unified frameless window frame (Windows 10 and Windows 11).
//!
//! `tao`'s `decorations(false).shadow(true)` already preserves `WS_CAPTION | WS_THICKFRAME |
//! WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX` (`0x00CF0000`), native drop shadow, Aero Snap,
//! and Win10/Win11 `WM_NCCALCSIZE` insets. This module closes the remaining Win32 gaps that make
//! Tauri windows blink or jump compared to Edge (`Chrome_WidgetWin_1`):
//! 1. Permanently preserving `WS_CLIPCHILDREN` via `WM_STYLECHANGING` so `tao`'s `apply_diff`
//!    (`window.show()`, maximize/restore, DPI transitions) can never strip it and let parent
//!    `WM_ERASEBKGND` overpaint the WebView2 child HWND.
//! 2. Stripping `CS_HREDRAW | CS_VREDRAW` from both `Tauri Window` and `WRY_WEBVIEW` so resizes
//!    and monitor DPI changes do not invalidate/erase the entire client surface.
//! 3. Honoring Windows' `WM_DPICHANGED` suggested rect on Windows 10 (matching Edge and Windows 11)
//!    instead of `tao`'s Win10 `conservative_rect` fallback, which drops frameless shadow insets
//!    and nudges the window against DWM's drag loop.
//! 4. Sizing `WRY_WEBVIEW` synchronously on `WM_SIZE` before `wry` calls `controller.SetBounds`.
//! 5. Suppressing `WM_NCACTIVATE` non-client repaints (`lParam = -1`) and using native
//!    `WM_SYSCOMMAND` / properly packed `WM_NCLBUTTONDOWN` coordinates for chrome actions.
use tauri::WebviewWindow;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::ReleaseCapture,
        Shell::{DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            FindWindowExW, GetClassLongPtrW, GetClientRect, GetCursorPos, GetWindowLongW, IsZoomed,
            PostMessageW, SetClassLongPtrW, SetWindowLongW, SetWindowPos, CS_HREDRAW, CS_VREDRAW,
            GCL_STYLE, GWL_STYLE, HTCAPTION, HTTOP, HTTOPLEFT, HTTOPRIGHT, SC_MAXIMIZE,
            SC_MINIMIZE, SC_RESTORE, SIZE_MINIMIZED, STYLESTRUCT, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, WINDOWPOS, WM_DPICHANGED, WM_NCACTIVATE,
            WM_NCDESTROY, WM_NCLBUTTONDOWN, WM_SIZE, WM_STYLECHANGING, WM_SYSCOMMAND,
            WM_WINDOWPOSCHANGING, WS_CLIPCHILDREN,
        },
    },
};
use windows_core::{w, PCWSTR};

const FRAMELESS_SUBCLASS_ID: usize = 0x5645_5252;

struct FramelessState {
    webview_hwnd: Option<HWND>,
    pending_dpi_rect: Option<RECT>,
}

fn with_clip_children_style(style: i32) -> i32 {
    style | WS_CLIPCHILDREN.0 as i32
}

fn without_redraw_class_styles(class_style: usize) -> usize {
    class_style & !((CS_HREDRAW | CS_VREDRAW).0 as usize)
}

fn is_gwl_style_change(wparam: usize) -> bool {
    (wparam as i32) == GWL_STYLE.0
}

fn should_apply_dpi_suggested_rect(flags: u32) -> bool {
    (flags & (SWP_NOMOVE.0 | SWP_NOSIZE.0)) == 0
}

unsafe fn strip_redraw_class_styles(hwnd: HWND) {
    // SAFETY: Caller passes a live HWND on the UI thread; stripping CS_HREDRAW|CS_VREDRAW only
    // stops automatic full-client invalidation on size changes (matching Edge's Chrome_WidgetWin_1).
    let current = unsafe { GetClassLongPtrW(hwnd, GCL_STYLE) };
    let next = without_redraw_class_styles(current);
    if next != current {
        let _ = unsafe { SetClassLongPtrW(hwnd, GCL_STYLE, next as isize) };
    }
}

unsafe fn find_and_harden_webview_hwnd(parent: HWND) -> Option<HWND> {
    // SAFETY: Queries the direct WRY_WEBVIEW container child owned by this top-level HWND.
    let child = unsafe { FindWindowExW(Some(parent), None, w!("WRY_WEBVIEW"), PCWSTR::null()) }
        .ok()
        .filter(|h| !h.is_invalid())?;
    unsafe { strip_redraw_class_styles(child) };
    Some(child)
}

unsafe fn ensure_webview_hwnd(parent: HWND, state: &mut FramelessState) -> Option<HWND> {
    if state.webview_hwnd.is_none() {
        state.webview_hwnd = unsafe { find_and_harden_webview_hwnd(parent) };
    }
    state.webview_hwnd
}

unsafe extern "system" fn frameless_anti_flicker_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    ref_data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        // SAFETY: Removes the subclass installed with FRAMELESS_SUBCLASS_ID and frees FramelessState
        // exactly once when the HWND is destroyed.
        let _ = unsafe {
            RemoveWindowSubclass(
                hwnd,
                Some(frameless_anti_flicker_proc),
                FRAMELESS_SUBCLASS_ID,
            )
        };
        if ref_data != 0 {
            drop(unsafe { Box::from_raw(ref_data as *mut FramelessState) });
        }
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_STYLECHANGING && is_gwl_style_change(wparam.0) && lparam.0 != 0 {
        // SAFETY: Win32 guarantees lParam points to STYLESTRUCT for WM_STYLECHANGING.
        let styles = unsafe { &mut *(lparam.0 as *mut STYLESTRUCT) };
        styles.styleNew |= WS_CLIPCHILDREN.0;
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_NCACTIVATE {
        // SAFETY: Passing lParam = -1 lets tao update focus state while instructing DefWindowProc
        // not to repaint the non-client caption strip on focus or restore changes.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, LPARAM(-1)) };
    }
    if msg == WM_DPICHANGED && ref_data != 0 && lparam.0 != 0 {
        // SAFETY: ref_data points to live FramelessState; lParam points to Windows' suggested RECT.
        // We let tao update its internal scale_factor and emit ScaleFactorChanged, while rewriting
        // its Win10 SetWindowPos back to Windows' suggested rect inside WM_WINDOWPOSCHANGING.
        let state = unsafe { &mut *(ref_data as *mut FramelessState) };
        let previous = state.pending_dpi_rect;
        state.pending_dpi_rect = Some(unsafe { *(lparam.0 as *const RECT) });
        let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        state.pending_dpi_rect = previous;
        return result;
    }
    if msg == WM_WINDOWPOSCHANGING && ref_data != 0 && lparam.0 != 0 {
        // SAFETY: ref_data points to live FramelessState; lParam points to WINDOWPOS.
        let state = unsafe { &mut *(ref_data as *mut FramelessState) };
        let wp = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
        if should_apply_dpi_suggested_rect(wp.flags.0) {
            if let Some(suggested) = state.pending_dpi_rect.take() {
                wp.x = suggested.left;
                wp.y = suggested.top;
                wp.cx = suggested.right - suggested.left;
                wp.cy = suggested.bottom - suggested.top;
            }
        }
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_SIZE && wparam.0 != SIZE_MINIMIZED as usize && ref_data != 0 {
        // SAFETY: Size the WRY_WEBVIEW container synchronously before wry calls
        // ICoreWebView2Controller::SetBounds so the child is never clipped to stale bounds.
        let state = unsafe { &mut *(ref_data as *mut FramelessState) };
        if let Some(webview) = unsafe { ensure_webview_hwnd(hwnd, state) } {
            let mut rc = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
                let width = rc.right - rc.left;
                let height = rc.bottom - rc.top;
                if width > 0 && height > 0 {
                    let _ = unsafe {
                        SetWindowPos(
                            webview,
                            None,
                            0,
                            0,
                            width,
                            height,
                            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                        )
                    };
                }
            }
        }
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: Forward all other messages untouched to tao's window proc.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

pub(crate) fn install(window: &WebviewWindow) {
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        if let Ok(handle) = target.hwnd() {
            let hwnd = HWND(handle.0);
            // SAFETY: Live top-level HWND owned by the main thread.
            unsafe {
                strip_redraw_class_styles(hwnd);
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                let next_style = with_clip_children_style(style);
                if next_style != style {
                    let _ = SetWindowLongW(hwnd, GWL_STYLE, next_style);
                }
                let webview_hwnd = find_and_harden_webview_hwnd(hwnd);
                let mut existing = 0usize;
                if GetWindowSubclass(
                    hwnd,
                    Some(frameless_anti_flicker_proc),
                    FRAMELESS_SUBCLASS_ID,
                    Some(&mut existing),
                )
                .as_bool()
                {
                    if existing != 0 {
                        let state = &mut *(existing as *mut FramelessState);
                        if state.webview_hwnd.is_none() {
                            state.webview_hwnd = webview_hwnd;
                        }
                    }
                    return;
                }
                let raw_state = Box::into_raw(Box::new(FramelessState {
                    webview_hwnd,
                    pending_dpi_rect: None,
                }));
                if !SetWindowSubclass(
                    hwnd,
                    Some(frameless_anti_flicker_proc),
                    FRAMELESS_SUBCLASS_ID,
                    raw_state as usize,
                )
                .as_bool()
                {
                    drop(Box::from_raw(raw_state));
                }
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TopResizeEdge {
    North,
    NorthWest,
    NorthEast,
}

fn hit_test_for_top_edge(edge: TopResizeEdge) -> u32 {
    match edge {
        TopResizeEdge::North => HTTOP,
        TopResizeEdge::NorthWest => HTTOPLEFT,
        TopResizeEdge::NorthEast => HTTOPRIGHT,
    }
}

fn pack_screen_point(x: i32, y: i32) -> LPARAM {
    let low = (x as i16) as u16 as usize;
    let high = ((y as i16) as u16 as usize) << 16;
    LPARAM((high | low) as isize)
}

fn begin_nc_drag(window: &WebviewWindow, hit: u32) -> Result<(), String> {
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            if let Ok(handle) = target.hwnd() {
                let mut cursor = POINT::default();
                // SAFETY: Releases WebView2 mouse capture and initiates Windows' native OS modal
                // move/resize loop with properly packed screen-space cursor coordinates.
                unsafe {
                    let _ = GetCursorPos(&mut cursor);
                    let _ = ReleaseCapture();
                    let _ = PostMessageW(
                        Some(HWND(handle.0)),
                        WM_NCLBUTTONDOWN,
                        WPARAM(hit as usize),
                        pack_screen_point(cursor.x, cursor.y),
                    );
                }
            }
        })
        .map_err(|e| e.to_string())
}

pub(crate) fn start_dragging(window: &WebviewWindow) -> Result<(), String> {
    begin_nc_drag(window, HTCAPTION)
}

pub(crate) fn start_top_resize(window: &WebviewWindow, edge: TopResizeEdge) -> Result<(), String> {
    begin_nc_drag(window, hit_test_for_top_edge(edge))
}

fn syscommand_for_toggle_maximize(maximized: bool) -> u32 {
    if maximized {
        SC_RESTORE
    } else {
        SC_MAXIMIZE
    }
}

pub(crate) fn is_maximized(window: &WebviewWindow) -> bool {
    window
        .hwnd()
        .map(|handle| {
            // SAFETY: IsZoomed only inspects the HWND's live Win32 maximized state.
            unsafe { IsZoomed(HWND(handle.0)).as_bool() }
        })
        .unwrap_or_else(|_| window.is_maximized().unwrap_or(false))
}

pub(crate) fn minimize(window: &WebviewWindow) -> Result<(), String> {
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            if let Ok(handle) = target.hwnd() {
                // SAFETY: Live top-level HWND; WM_SYSCOMMAND triggers native DWM minimize animation.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(handle.0)),
                        WM_SYSCOMMAND,
                        WPARAM(SC_MINIMIZE as usize),
                        LPARAM(0),
                    );
                }
            }
        })
        .map_err(|e| e.to_string())
}

pub(crate) fn toggle_maximize(window: &WebviewWindow) -> Result<(), String> {
    let target = window.clone();
    window
        .run_on_main_thread(move || {
            if let Ok(handle) = target.hwnd() {
                let hwnd = HWND(handle.0);
                // SAFETY: Live top-level HWND; WM_SYSCOMMAND plays native DWM maximize/restore
                // animations without tao's SetWindowLong/SWP_FRAMECHANGED flicker.
                unsafe {
                    let cmd = syscommand_for_toggle_maximize(IsZoomed(hwnd).as_bool());
                    let _ =
                        PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0));
                }
            }
        })
        .map_err(|e| e.to_string())
}

fn apps_use_dark_from_dword(apps_use_light_theme: u32) -> bool {
    apps_use_light_theme == 0
}

pub(crate) fn system_prefers_dark() -> bool {
    windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .ok()
        .and_then(|key| key.get_u32("AppsUseLightTheme").ok())
        .is_some_and(apps_use_dark_from_dword)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_children_bit_is_added_idempotently() {
        let base = 0x14CF_0000_u32 as i32;
        let clipped = with_clip_children_style(base);
        assert_ne!(clipped & WS_CLIPCHILDREN.0 as i32, 0);
        assert_eq!(with_clip_children_style(clipped), clipped);
    }

    #[test]
    fn redraw_class_styles_are_cleared_without_touching_other_flags() {
        // Tauri Window registers CS_HREDRAW | CS_VREDRAW | CS_OWNDC (0x0023);
        // WRY_WEBVIEW registers CS_HREDRAW | CS_VREDRAW (0x0003).
        assert_eq!(without_redraw_class_styles(0x0023), 0x0020);
        assert_eq!(without_redraw_class_styles(0x0003), 0x0000);
        assert_eq!(without_redraw_class_styles(0x0008), 0x0008);
    }

    #[test]
    fn style_changing_matches_gwl_style_for_sign_and_zero_extended_wparam() {
        let sign_extended = GWL_STYLE.0 as isize as usize;
        let zero_extended = (GWL_STYLE.0 as u32) as usize;
        let ex_style = (-20_i32) as isize as usize;
        assert!(is_gwl_style_change(sign_extended));
        assert!(is_gwl_style_change(zero_extended));
        assert!(!is_gwl_style_change(ex_style));
    }

    #[test]
    fn dpi_suggested_rect_applies_only_to_move_and_resize_swp() {
        assert!(should_apply_dpi_suggested_rect(
            (SWP_NOZORDER | SWP_NOACTIVATE).0
        ));
        assert!(!should_apply_dpi_suggested_rect(
            (SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE).0
        ));
        assert!(!should_apply_dpi_suggested_rect(SWP_NOMOVE.0));
        assert!(!should_apply_dpi_suggested_rect(SWP_NOSIZE.0));
    }

    #[test]
    fn toggle_maximize_selects_native_syscommand() {
        assert_eq!(syscommand_for_toggle_maximize(false), SC_MAXIMIZE);
        assert_eq!(syscommand_for_toggle_maximize(true), SC_RESTORE);
    }

    #[test]
    fn dark_theme_registry_flag_maps_zero_to_dark() {
        assert!(apps_use_dark_from_dword(0));
        assert!(!apps_use_dark_from_dword(1));
    }

    #[test]
    fn top_resize_edges_map_to_win32_hit_tests_and_pack_signed_coords() {
        assert_eq!(hit_test_for_top_edge(TopResizeEdge::North), HTTOP);
        assert_eq!(hit_test_for_top_edge(TopResizeEdge::NorthWest), HTTOPLEFT);
        assert_eq!(hit_test_for_top_edge(TopResizeEdge::NorthEast), HTTOPRIGHT);
        // Multi-monitor setups can have negative screen coordinates.
        let packed = pack_screen_point(-120, 45).0 as u32;
        assert_eq!((packed & 0xffff) as i16, -120);
        assert_eq!((packed >> 16) as i16, 45);
    }
}
