//! Tint the real Windows caption instead of replacing its hit testing and system buttons.
use tauri::{window::Color, WebviewWindow};
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR},
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        },
    },
};

const DEFAULT_COLOR: u32 = 0xffff_ffff;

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
            {
                if DwmSetWindowAttribute(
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
}
