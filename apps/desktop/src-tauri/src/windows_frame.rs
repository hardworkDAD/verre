//! Native Windows helpers for Verre's unified frameless window frame (Windows 10 and Windows 11).
//!
//! `tao`'s `decorations(false).shadow(true)` already preserves `WS_CAPTION | WS_THICKFRAME |
//! WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX` (`0x00CF0000`), native drop shadow, Aero Snap,
//! and Win10/Win11 `WM_NCCALCSIZE` insets. This module closes two remaining Win32 gaps:
//! 1. Suppressing `WM_NCACTIVATE` non-client repaints (`lParam = -1`) so focus/restore transitions
//!    never flash the classic OS caption strip.
//! 2. Sending `WM_SYSCOMMAND` (`SC_MINIMIZE`, `SC_MAXIMIZE`, `SC_RESTORE`) directly so window
//!    buttons play native DWM animations instead of `tao`'s `apply_diff` frame-reset pass.
use tauri::WebviewWindow;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::ReleaseCapture,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetCursorPos, GetWindowLongW, IsZoomed, PostMessageW, SetWindowLongW, GWL_STYLE, HTTOP,
            HTTOPLEFT, HTTOPRIGHT, SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE, WM_NCACTIVATE,
            WM_NCDESTROY, WM_NCLBUTTONDOWN, WM_SYSCOMMAND, WS_CLIPCHILDREN,
        },
    },
};

const FRAMELESS_SUBCLASS_ID: usize = 0x5645_5252;

unsafe extern "system" fn frameless_anti_flicker_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _ref_data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        // SAFETY: Removes the subclass installed with FRAMELESS_SUBCLASS_ID on this live HWND.
        let _ = unsafe {
            RemoveWindowSubclass(
                hwnd,
                Some(frameless_anti_flicker_proc),
                FRAMELESS_SUBCLASS_ID,
            )
        };
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_NCACTIVATE {
        // SAFETY: Passing lParam = -1 lets tao update focus state while instructing DefWindowProc
        // not to repaint the non-client caption strip on focus or restore changes.
        return unsafe { DefSubclassProc(hwnd, msg, wparam, LPARAM(-1)) };
    }
    // SAFETY: Forward all other messages untouched to tao's window proc.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn with_clip_children_style(style: i32) -> i32 {
    style | WS_CLIPCHILDREN.0 as i32
}

pub(crate) fn install(window: &WebviewWindow) {
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        if let Ok(handle) = target.hwnd() {
            let hwnd = HWND(handle.0);
            // SAFETY: Live top-level HWND owned by the main thread; adding WS_CLIPCHILDREN keeps
            // parent WM_ERASEBKGND/WM_PAINT from overpainting the WebView2 child HWND, and the
            // subclass ID is unique to Verre.
            unsafe {
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                let next_style = with_clip_children_style(style);
                if next_style != style {
                    let _ = SetWindowLongW(hwnd, GWL_STYLE, next_style);
                }
                let _ = SetWindowSubclass(
                    hwnd,
                    Some(frameless_anti_flicker_proc),
                    FRAMELESS_SUBCLASS_ID,
                    0,
                );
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

pub(crate) fn start_top_resize(window: &WebviewWindow, edge: TopResizeEdge) -> Result<(), String> {
    let target = window.clone();
    let hit = hit_test_for_top_edge(edge);
    window
        .run_on_main_thread(move || {
            if let Ok(handle) = target.hwnd() {
                let mut cursor = POINT::default();
                // SAFETY: Releases WebView2 mouse capture and initiates Windows' native OS modal
                // resize loop on the top edge or top corner with screen-space cursor coordinates.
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
