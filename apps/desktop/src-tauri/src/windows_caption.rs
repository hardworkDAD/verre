//! Tint the real Windows 11 caption, and on Windows 10 (where DWM rejects caption tinting)
//! collapse only the non-client caption strip via `WM_NCCALCSIZE` while preserving native frame
//! styles, resize borders, drop shadow, and Aero Snap.
use std::sync::OnceLock;

use tauri::{window::Color, WebviewWindow};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::MARGINS,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            IsZoomed, SetWindowPos, SystemParametersInfoW, NCCALCSIZE_PARAMS, SPI_GETHIGHCONTRAST,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_NCCALCSIZE, WM_NCDESTROY,
        },
    },
};

const DEFAULT_COLOR: u32 = 0xffff_ffff;
const WIN11_FIRST_BUILD: u32 = 22000;
const WIN10_FRAMELESS_SUBCLASS_ID: usize = 0x5645_5252;

fn parse_build_number(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok()
}

fn current_windows_build() -> Option<u32> {
    let key = windows_registry::LOCAL_MACHINE
        .open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .ok()?;
    let raw = key.get_string("CurrentBuildNumber").ok()?;
    parse_build_number(&raw)
}

/// `DWMWA_CAPTION_COLOR` and `DWMWA_TEXT_COLOR` were added in Windows 11 (build 22000).
/// Windows 10 rejects them with `E_INVALIDARG`, leaving a mismatched native title bar.
pub(crate) fn supports_native_caption_tint() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED
        .get_or_init(|| current_windows_build().is_some_and(|build| build >= WIN11_FIRST_BUILD))
}

fn nccalcsize_top_edge(orig_top: i32, frame_inset: i32, maximized: bool) -> i32 {
    if maximized {
        orig_top + frame_inset.max(0)
    } else {
        orig_top
    }
}

unsafe extern "system" fn win10_frameless_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    _ref_data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        // SAFETY: Removing the subclass installed with WIN10_FRAMELESS_SUBCLASS_ID on this HWND.
        let _ = unsafe {
            RemoveWindowSubclass(
                hwnd,
                Some(win10_frameless_proc),
                WIN10_FRAMELESS_SUBCLASS_ID,
            )
        };
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    if msg == WM_NCCALCSIZE && lparam.0 != 0 {
        // SAFETY: For WM_NCCALCSIZE, Windows passes NCCALCSIZE_PARAMS* when wParam != 0 and RECT*
        // when wParam == 0. DefSubclassProc populates the exact DPI-scaled left/right/bottom resize
        // insets; we then restore the top edge so the themed WebView replaces only the caption bar.
        unsafe {
            let rect = if wparam.0 != 0 {
                &mut (*(lparam.0 as *mut NCCALCSIZE_PARAMS)).rgrc[0]
            } else {
                &mut *(lparam.0 as *mut RECT)
            };
            let orig_top = rect.top;
            let orig_left = rect.left;
            let _ = DefSubclassProc(hwnd, msg, wparam, lparam);
            let frame_inset = (rect.left - orig_left).max(0);
            rect.top = nccalcsize_top_edge(orig_top, frame_inset, IsZoomed(hwnd).as_bool());
        }
        return LRESULT(0);
    }
    // SAFETY: Forwarding unhandled messages down the Win32 subclass chain.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Removes only the untintable Windows 10 caption strip while retaining `WS_CAPTION`, resize
/// borders, drop shadow, and Aero Snap on the native HWND.
pub(crate) fn install_win10_frameless(window: &WebviewWindow, show_after: bool) {
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        if let Ok(handle) = target.hwnd() {
            let hwnd = HWND(handle.0);
            let margins = MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 1,
                cyBottomHeight: 0,
            };
            // SAFETY: Live top-level HWND owned by the main thread; subclass ID is unique to Verre.
            unsafe {
                let _ = SetWindowSubclass(
                    hwnd,
                    Some(win10_frameless_proc),
                    WIN10_FRAMELESS_SUBCLASS_ID,
                    0,
                );
                let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        if show_after {
            let _ = target.show();
        }
    });
}

fn caption_colors(background: Option<Color>) -> (u32, u32) {
    let Some(Color(r, g, b, _)) = background else {
        return (DEFAULT_COLOR, DEFAULT_COLOR);
    };
    let linear = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let luminance = 0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b);
    let text = if luminance > 0.179 {
        0x000000
    } else {
        0xffffff
    };
    (u32::from_le_bytes([r, g, b, 0]), text)
}

fn system_colors_required() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETHIGHCONTRAST writes one HIGHCONTRASTW into the provided buffer.
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some(std::ptr::from_mut(&mut contrast).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_err()
        || contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

pub(crate) fn apply(window: &WebviewWindow, background: Option<Color>) {
    if !supports_native_caption_tint() {
        return;
    }
    let target = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(handle) = target.hwnd() else { return };
        let (caption, text) = caption_colors(if system_colors_required() {
            None
        } else {
            background
        });
        // SAFETY: This is the live main-window HWND and each DWM attribute reads one COLORREF.
        // Older Windows versions may not support these attributes; keep the native default there.
        unsafe {
            if DwmSetWindowAttribute(
                HWND(handle.0),
                DWMWA_CAPTION_COLOR,
                std::ptr::from_ref(&caption).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && DwmSetWindowAttribute(
                    HWND(handle.0),
                    DWMWA_TEXT_COLOR,
                    std::ptr::from_ref(&text).cast(),
                    std::mem::size_of::<u32>() as u32,
                )
                .is_ok()
            {
                trace_accepted_color(caption, text);
            }
        }
    });
}

/// The color attributes support Set but not Get. Installer smoke checks that Windows accepted
/// both exact COLORREFs on the installed app's native HWND. Disabled outside explicit CI runs.
fn trace_accepted_color(caption: u32, text: u32) {
    use std::io::Write as _;
    if std::env::var("VERRE_VERIFY_NATIVE_CAPTION").as_deref() != Ok("1") {
        return;
    }
    let Some(home) = std::env::var_os("VERRE_HOME") else {
        return;
    };
    if let Ok(mut trace) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(std::path::Path::new(&home).join("windows-caption-check.log"))
    {
        let _ = writeln!(trace, "{caption:08x} {text:08x}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_uses_colorref_order_and_contrasting_text() {
        assert_eq!(
            caption_colors(Some(Color(244, 236, 216, 255))),
            (0x00d8ecf4, 0)
        );
        assert_eq!(
            caption_colors(Some(Color(13, 18, 23, 255))),
            (0x0017120d, 0xffffff)
        );
        assert_eq!(caption_colors(None), (DEFAULT_COLOR, DEFAULT_COLOR));
    }

    #[test]
    fn win11_build_detection_distinguishes_win10_and_win11() {
        assert_eq!(parse_build_number("19045"), Some(19045));
        assert!(parse_build_number("19045").unwrap() < WIN11_FIRST_BUILD);
        assert!(parse_build_number("20348").unwrap() < WIN11_FIRST_BUILD);
        assert!(parse_build_number(" 22000 ").unwrap() >= WIN11_FIRST_BUILD);
        assert!(parse_build_number("26100").unwrap() >= WIN11_FIRST_BUILD);
        assert_eq!(parse_build_number(""), None);
        assert_eq!(parse_build_number("unknown"), None);
    }

    #[test]
    fn nccalcsize_top_edge_keeps_normal_flush_and_insets_maximized() {
        assert_eq!(nccalcsize_top_edge(120, 8, false), 120);
        assert_eq!(nccalcsize_top_edge(-8, 8, true), 0);
        assert_eq!(nccalcsize_top_edge(-10, 10, true), 0);
        assert_eq!(nccalcsize_top_edge(-8, -4, true), -8);
    }
}
