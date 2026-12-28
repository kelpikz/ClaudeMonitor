//! Direct2D/DirectWrite tray status icon renderer and RAII `HICON` conversion.
//!
//! Renders a rounded status tile colored by worst provider severity (`Green`, `Amber`,
//! `Red`, `Grey`) containing either the crisp `% left` badge number or Claude's
//! starburst mark when no percentage is available.

use std::ffi::c_void;
use std::ptr;

use claudemonitor_core::models::{IconColor, TrayView};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, DestroyIcon, HICON, ICONINFO};
use windows::core::BOOL;

use crate::d2d::{BgraBitmap, D2dRenderer};
use crate::dpi::scale_for_dpi;
use crate::error::WinError;

/// Base 96-DPI system tray icon size in pixels.
const BASE_TRAY_ICON_SIZE: i32 = 16;

/// Rounded tile corner radius expressed as a fraction of icon size.
const TILE_CORNER_RATIO: f32 = 0.24;

/// RAII wrapper around a Win32 `HICON` that calls `DestroyIcon` on drop.
#[derive(Debug)]
pub struct OwnedHicon(HICON);

impl OwnedHicon {
    /// Wrap an owned raw Win32 `HICON`.
    pub fn from_raw(hicon: HICON) -> Result<Self, WinError> {
        if hicon.is_invalid() || hicon.0.is_null() {
            return Err(WinError::InvalidArgument("null HICON".to_string()));
        }
        Ok(Self(hicon))
    }

    /// Borrow the underlying raw `HICON` handle.
    pub fn raw(&self) -> HICON {
        self.0
    }
}

impl Drop for OwnedHicon {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

/// Map a severity [`IconColor`] to its status tile RGB fill color.
pub const fn status_tile_rgb(color: IconColor) -> (u8, u8, u8) {
    match color {
        IconColor::Green => (46, 160, 67),
        IconColor::Amber => (210, 153, 34),
        IconColor::Red => (218, 54, 51),
        IconColor::Grey => (130, 130, 130),
    }
}

/// Choose a high-contrast foreground color for digits drawn inside a status tile.
const fn badge_foreground_rgb(color: IconColor) -> (u8, u8, u8) {
    match color {
        IconColor::Amber => (20, 20, 20),
        IconColor::Green | IconColor::Red | IconColor::Grey => (255, 255, 255),
    }
}

/// Return the DPI-scaled square tray icon dimension (16px at 96 DPI, 20px at 120 DPI, 32px at 192 DPI).
pub fn tray_icon_size_for_dpi(dpi: u32) -> u32 {
    scale_for_dpi(BASE_TRAY_ICON_SIZE, dpi).clamp(16, 64) as u32
}

/// Render a [`TrayView`] into a premultiplied BGRA bitmap of `size`×`size` pixels.
pub fn render_tray_icon_bitmap(
    renderer: &D2dRenderer,
    view: &TrayView,
    size: u32,
) -> Result<BgraBitmap, WinError> {
    if size == 0 {
        return Err(WinError::InvalidArgument(
            "tray icon size must be positive".to_string(),
        ));
    }

    let size_f = size as f32;
    let fill_rgb = status_tile_rgb(view.icon_color);
    let fg_rgb = badge_foreground_rgb(view.icon_color);

    renderer.render_bgra(size, size, |rt, d2d| {
        let tile_brush = d2d.solid_brush(rt, fill_rgb, 1.0)?;
        let radius = size_f * TILE_CORNER_RATIO;
        let rounded = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: size_f,
                bottom: size_f,
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { rt.FillRoundedRectangle(&rounded, &tile_brush) };

        if let Some(pct) = view.badge_remaining_pct {
            let clamped = pct.min(100);
            let label = clamped.to_string();
            let font_ratio = if clamped >= 100 { 0.48 } else { 0.62 };
            let fmt = d2d.ui_text_format(
                (size_f * font_ratio).max(7.0),
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            )?;
            let text_brush = d2d.solid_brush(rt, fg_rgb, 1.0)?;
            let rect = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: size_f,
                bottom: size_f,
            };
            d2d.draw_text(rt, &label, &fmt, rect, &text_brush);
        } else {
            let inset = size_f * 0.14;
            d2d.draw_claude_starburst(rt, inset, inset, size_f - 2.0 * inset, fg_rgb, 1.0)?;
        }

        Ok(())
    })
}

/// Convert a premultiplied BGRA bitmap into an owned Win32 32bpp alpha `HICON`.
///
/// Windows multiplies RGB by alpha when drawing a 32bpp `HICON` via `DrawIconEx` / Explorer,
/// so the premultiplied Direct2D pixels are un-premultiplied to straight BGRA before copying.
pub fn hicon_from_bgra(bitmap: &BgraBitmap) -> Result<OwnedHicon, WinError> {
    if bitmap.width == 0 || bitmap.height == 0 {
        return Err(WinError::InvalidArgument(
            "cannot build HICON from empty bitmap".to_string(),
        ));
    }

    let straight_bgra = bitmap.to_bgra_straight();
    let expected = (bitmap.width as usize) * (bitmap.height as usize) * 4;
    if straight_bgra.len() != expected {
        return Err(WinError::InvalidArgument(
            "bitmap pixel buffer length mismatch".to_string(),
        ));
    }

    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return Err(WinError::last_os("GetDC(screen)"));
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bitmap.width as i32,
            biHeight: -(bitmap.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut c_void = ptr::null_mut();
    let color_bmp =
        unsafe { CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) };
    unsafe {
        let _ = ReleaseDC(None, screen_dc);
    }

    let color_bmp = match color_bmp {
        Ok(hbmp) if !hbmp.is_invalid() && !bits.is_null() => hbmp,
        Ok(hbmp) => {
            if !hbmp.is_invalid() {
                unsafe {
                    let _ = DeleteObject(hbmp.into());
                }
            }
            return Err(WinError::last_os("CreateDIBSection(HICON)"));
        }
        Err(err) => return Err(WinError::api("CreateDIBSection(HICON)", err)),
    };

    unsafe {
        ptr::copy_nonoverlapping(straight_bgra.as_ptr(), bits.cast::<u8>(), expected);
    }

    let mask_bmp = unsafe { CreateBitmap(bitmap.width as i32, bitmap.height as i32, 1, 1, None) };
    if mask_bmp.is_invalid() {
        unsafe {
            let _ = DeleteObject(color_bmp.into());
        }
        return Err(WinError::last_os("CreateBitmap(HICON mask)"));
    }

    let icon_info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };

    let hicon_res = unsafe { CreateIconIndirect(&icon_info) }
        .map_err(|err| WinError::api("CreateIconIndirect", err));

    unsafe {
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
    }

    OwnedHicon::from_raw(hicon_res?)
}

/// Render a [`TrayView`] at the DPI-appropriate icon size and convert it to an [`OwnedHicon`].
pub fn create_tray_hicon(
    renderer: &D2dRenderer,
    view: &TrayView,
    dpi: u32,
) -> Result<OwnedHicon, WinError> {
    let size = tray_icon_size_for_dpi(dpi);
    let bitmap = render_tray_icon_bitmap(renderer, view, size)?;
    hicon_from_bgra(&bitmap)
}
