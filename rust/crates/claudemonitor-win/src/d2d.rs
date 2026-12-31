//! Offscreen Direct2D, DirectWrite, and WIC rendering engine plus provider mark artwork.
//!
//! Renders crisp, anti-aliased premultiplied BGRA bitmaps for Win32 layered windows and
//! straight RGBA bitmaps for Slint `Image::from_rgba8`.

use std::f32::consts::{FRAC_PI_2, TAU};
use std::ffi::c_void;
use std::io::Cursor;
use std::ops::Range;
use std::ptr;
use std::sync::OnceLock;

use claudemonitor_core::models::ProviderId;
use windows::Win32::Foundation::{HWND, POINT, RPC_E_CHANGED_MODE, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_FILL_MODE_WINDING, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_BITMAP_PROPERTIES, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_QUADRATIC_BEZIER_SEGMENT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap, ID2D1Factory,
    ID2D1RenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_PARAGRAPH_ALIGNMENT, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapCacheOnDemand,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow};
use windows::core::PCWSTR;

use crate::bridge::to_wide_null;
use crate::error::WinError;

/// Embedded monochrome OpenAI blossom mask, rescaled in coverage space before tinting.
const CODEX_GLYPH_PNG_BYTES: &[u8] = include_bytes!("../../../assets/codex_glyph.png");

/// Canonical Anthropic terracotta RGB color for Claude's starburst mark.
pub const CLAUDE_GLYPH_RGB: (u8, u8, u8) = (217, 119, 87);
/// High-contrast near-white RGB color for Codex's mark on dark surfaces.
pub const CODEX_DARK_THEME_RGB: (u8, u8, u8) = (245, 245, 245);
/// High-contrast near-black RGB color for Codex's mark on light surfaces.
pub const CODEX_LIGHT_THEME_RGB: (u8, u8, u8) = (26, 26, 26);

/// Google blue RGB color for Gemini's spark mark.
pub const GEMINI_GLYPH_RGB: (u8, u8, u8) = (66, 133, 244);

/// Gemini spark proportions: distance of the four points, and how far the sides curve inward.
const GEMINI_POINT_RADIUS: f32 = 0.48;
const GEMINI_CURVE_RADIUS: f32 = 0.10;

/// Claude starburst geometry proportions (11 tapered rays around center).
const CLAUDE_RAY_COUNT: usize = 11;
const CLAUDE_RAY_INNER_RADIUS: f32 = 0.06;
const CLAUDE_RAY_OUTER_RADIUS: f32 = 0.47;
const CLAUDE_RAY_INNER_HALF_WIDTH: f32 = 0.055;
const CLAUDE_RAY_OUTER_HALF_WIDTH: f32 = 0.032;

/// Premultiplied 32bpp BGRA bitmap (top-down row order), ready for `UpdateLayeredWindow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgraBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl BgraBitmap {
    /// Convert premultiplied BGRA pixels into straight-alpha RGBA pixels.
    pub fn to_rgba_straight(&self) -> RgbaBitmap {
        let mut out = vec![0u8; self.pixels.len()];
        for (src, dst) in self
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            let a = src[3];
            if a == 0 {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            } else if a == 255 {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = 255;
            } else {
                let af = a as f32 / 255.0;
                dst[0] = ((src[2] as f32 / af).round()).clamp(0.0, 255.0) as u8;
                dst[1] = ((src[1] as f32 / af).round()).clamp(0.0, 255.0) as u8;
                dst[2] = ((src[0] as f32 / af).round()).clamp(0.0, 255.0) as u8;
                dst[3] = a;
            }
        }
        RgbaBitmap {
            width: self.width,
            height: self.height,
            pixels: out,
        }
    }

    /// Convert premultiplied BGRA pixels into straight-alpha BGRA pixels (for `CreateIconIndirect`).
    pub fn to_bgra_straight(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.pixels.len()];
        for (src, dst) in self
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            let a = src[3];
            if a == 0 {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            } else if a == 255 {
                dst.copy_from_slice(src);
            } else {
                let af = a as f32 / 255.0;
                dst[0] = ((src[0] as f32 / af).round()).clamp(0.0, 255.0) as u8;
                dst[1] = ((src[1] as f32 / af).round()).clamp(0.0, 255.0) as u8;
                dst[2] = ((src[2] as f32 / af).round()).clamp(0.0, 255.0) as u8;
                dst[3] = a;
            }
        }
        out
    }

    /// Return a smaller copy that fits in this space and keeps its shape.
    ///
    /// Each new pixel is the mean of the pixels that it replaces, so thin lines stay visible.
    pub fn shrunk_to_fit(&self, max_width: u32, max_height: u32) -> BgraBitmap {
        let scale = f64::min(
            f64::from(max_width) / f64::from(self.width.max(1)),
            f64::from(max_height) / f64::from(self.height.max(1)),
        );
        if scale >= 1.0 {
            return self.clone();
        }
        let shrunk = |length: u32| (f64::from(length) * scale).round().max(1.0) as u32;
        let (width, height) = (shrunk(self.width), shrunk(self.height));
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            let rows = source_range(y, height, self.height);
            for x in 0..width {
                let columns = source_range(x, width, self.width);
                pixels.extend(self.mean_pixel(columns, rows.clone()));
            }
        }
        BgraBitmap {
            width,
            height,
            pixels,
        }
    }

    /// Return the mean of the pixels in these columns and rows.
    fn mean_pixel(&self, columns: Range<u32>, rows: Range<u32>) -> [u8; 4] {
        let count = (columns.len() * rows.len()) as u32;
        let mut sums = [0u32; 4];
        for y in rows {
            let start = ((y * self.width + columns.start) * 4) as usize;
            let row = &self.pixels[start..start + columns.len() * 4];
            for pixel in row.as_chunks::<4>().0 {
                for (sum, &byte) in sums.iter_mut().zip(pixel) {
                    *sum += u32::from(byte);
                }
            }
        }
        sums.map(|sum| ((sum + count / 2) / count) as u8)
    }
}

/// Return the pixels of a long side that one pixel of the shorter side replaces.
fn source_range(index: u32, short: u32, long: u32) -> Range<u32> {
    let start = index * long / short;
    let end = (index + 1) * long / short;
    start..end.max(start + 1)
}

/// Straight-alpha 32bpp RGBA bitmap (top-down row order), ready for `slint::Image::from_rgba8`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaBitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaBitmap {
    /// Convert straight RGBA pixels into premultiplied BGRA pixels.
    pub fn to_bgra_premultiplied(&self) -> BgraBitmap {
        let mut out = vec![0u8; self.pixels.len()];
        for (src, dst) in self
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
        {
            let a = src[3] as u32;
            dst[0] = ((src[2] as u32 * a + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * a + 127) / 255) as u8;
            dst[2] = ((src[0] as u32 * a + 127) / 255) as u8;
            dst[3] = src[3];
        }
        BgraBitmap {
            width: self.width,
            height: self.height,
            pixels: out,
        }
    }

    /// Encode this RGBA bitmap as a standard PNG byte stream.
    pub fn encode_png(&self) -> Result<Vec<u8>, WinError> {
        if self.width == 0 || self.height == 0 {
            return Err(WinError::InvalidArgument(
                "cannot encode zero-sized PNG".to_string(),
            ));
        }
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|err| WinError::Message(format!("PNG header error: {err}")))?;
            writer
                .write_image_data(&self.pixels)
                .map_err(|err| WinError::Message(format!("PNG write error: {err}")))?;
        }
        Ok(out)
    }
}

/// Decoded single-channel alpha mask for the embedded Codex mark.
struct AlphaMask {
    width: u32,
    height: u32,
    alpha: Vec<u8>,
}

/// Decode and cache `rust/assets/codex_glyph.png` once as a single-channel coverage mask.
fn codex_source_mask() -> Result<&'static AlphaMask, WinError> {
    static MASK: OnceLock<Result<AlphaMask, String>> = OnceLock::new();
    let res = MASK.get_or_init(|| decode_png_alpha_mask(CODEX_GLYPH_PNG_BYTES));
    match res {
        Ok(mask) => Ok(mask),
        Err(msg) => Err(WinError::Message(msg.clone())),
    }
}

/// Decode PNG bytes into a single-channel coverage mask (`0..=255`).
fn decode_png_alpha_mask(bytes: &[u8]) -> Result<AlphaMask, String> {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("failed to read codex_glyph.png info: {e}"))?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| "codex_glyph.png output buffer size overflow".to_string())?;
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("failed to decode codex_glyph.png frame: {e}"))?;
    let raw = &buf[..info.buffer_size()];

    let pixel_count = (info.width as usize) * (info.height as usize);
    let mut alpha = Vec::with_capacity(pixel_count);
    match info.color_type {
        png::ColorType::Grayscale => alpha.extend_from_slice(raw),
        png::ColorType::GrayscaleAlpha => {
            for px in raw.as_chunks::<2>().0 {
                let v = ((px[0] as u32 * px[1] as u32 + 127) / 255) as u8;
                alpha.push(v);
            }
        }
        png::ColorType::Rgb => {
            for px in raw.as_chunks::<3>().0 {
                alpha.push(px[0].max(px[1]).max(px[2]));
            }
        }
        png::ColorType::Rgba => {
            for px in raw.as_chunks::<4>().0 {
                let lum = px[0].max(px[1]).max(px[2]);
                let v = ((lum as u32 * px[3] as u32 + 127) / 255) as u8;
                alpha.push(v);
            }
        }
        other => {
            return Err(format!("unsupported codex_glyph.png color type: {other:?}"));
        }
    }

    Ok(AlphaMask {
        width: info.width,
        height: info.height,
        alpha,
    })
}

/// Resample a single-channel alpha mask to `(dst_w, dst_h)` using area averaging on coverage.
///
/// Resizing coverage in `L` space before applying flat RGB color guarantees zero premultiplied
/// color drift at anti-aliased edges regardless of target size.
fn resample_alpha_mask(src: &AlphaMask, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut dst = vec![0u8; (dst_w * dst_h) as usize];
    let scale_x = src.width as f32 / dst_w as f32;
    let scale_y = src.height as f32 / dst_h as f32;

    for dy in 0..dst_h {
        let y0 = dy as f32 * scale_y;
        let y1 = ((dy + 1) as f32 * scale_y).min(src.height as f32);
        let sy_start = y0.floor() as u32;
        let sy_end = y1.ceil().min(src.height as f32) as u32;

        for dx in 0..dst_w {
            let x0 = dx as f32 * scale_x;
            let x1 = ((dx + 1) as f32 * scale_x).min(src.width as f32);
            let sx_start = x0.floor() as u32;
            let sx_end = x1.ceil().min(src.width as f32) as u32;

            let mut sum = 0.0f32;
            let mut weight = 0.0f32;

            for sy in sy_start..sy_end {
                let wy = (y1.min((sy + 1) as f32) - y0.max(sy as f32)).max(0.0);
                let row_offset = (sy * src.width) as usize;
                for sx in sx_start..sx_end {
                    let wx = (x1.min((sx + 1) as f32) - x0.max(sx as f32)).max(0.0);
                    let w = wx * wy;
                    sum += src.alpha[row_offset + sx as usize] as f32 * w;
                    weight += w;
                }
            }

            let cov = if weight > 0.0 {
                (sum / weight).round().clamp(0.0, 255.0) as u8
            } else {
                0
            };
            dst[(dy * dst_w + dx) as usize] = cov;
        }
    }
    dst
}

/// Tint a single-channel coverage mask into premultiplied BGRA bytes with exact RGB `(r, g, b)`.
fn tint_mask_to_premultiplied_bgra(mask: &[u8], rgb: (u8, u8, u8)) -> Vec<u8> {
    let mut out = Vec::with_capacity(mask.len() * 4);
    let (r, g, b) = (rgb.0 as u32, rgb.1 as u32, rgb.2 as u32);
    for &a in mask {
        let a32 = a as u32;
        out.push(((b * a32 + 127) / 255) as u8);
        out.push(((g * a32 + 127) / 255) as u8);
        out.push(((r * a32 + 127) / 255) as u8);
        out.push(a);
    }
    out
}

/// Construct a Direct2D 2D point (`windows_numerics::Vector2`) safely using `D2D1_ELLIPSE`.
#[macro_export]
macro_rules! d2d_point {
    ($x:expr, $y:expr) => {{
        let mut p = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE::default().point;
        p.X = $x;
        p.Y = $y;
        p
    }};
}

/// Build a `D2D1_COLOR_F` from 8-bit RGB channels and an alpha in `[0.0, 1.0]`.
pub fn d2d_color(rgb: (u8, u8, u8), alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: rgb.0 as f32 / 255.0,
        g: rgb.1 as f32 / 255.0,
        b: rgb.2 as f32 / 255.0,
        a: alpha,
    }
}

/// RAII guard that calls `CoUninitialize` only after every COM interface field is dropped.
struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Reusable Direct2D + DirectWrite + WIC offscreen renderer bound to one thread.
///
/// Field declaration order is load-bearing: Rust drops fields top-to-bottom, so
/// `_com_guard` MUST remain the final field to ensure all COM factories are released
/// before `CoUninitialize` runs.
pub struct D2dRenderer {
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    wic_factory: IWICImagingFactory,
    _com_guard: ComGuard,
}

impl D2dRenderer {
    /// Initialize COM (if not already initialized on this thread) and create D2D/DWrite/WIC factories.
    pub fn new() -> Result<Self, WinError> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let com_initialized = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(WinError::api(
                "CoInitializeEx",
                windows::core::Error::from(hr),
            ));
        };
        let com_guard = ComGuard(com_initialized);

        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(|err| WinError::api("D2D1CreateFactory", err))?;

        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
                .map_err(|err| WinError::api("DWriteCreateFactory", err))?;

        let wic_factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(|err| WinError::api("CoCreateInstance(WICImagingFactory)", err))?;

        Ok(Self {
            d2d_factory,
            dwrite_factory,
            wic_factory,
            _com_guard: com_guard,
        })
    }

    /// Access the underlying Direct2D factory.
    pub fn d2d_factory(&self) -> &ID2D1Factory {
        &self.d2d_factory
    }

    /// Access the underlying DirectWrite factory.
    pub fn dwrite_factory(&self) -> &IDWriteFactory {
        &self.dwrite_factory
    }

    /// Render onto an offscreen WIC `PBGRA` bitmap using Direct2D and return the finished pixels.
    pub fn render_bgra<F>(&self, width: u32, height: u32, draw: F) -> Result<BgraBitmap, WinError>
    where
        F: FnOnce(&ID2D1RenderTarget, &Self) -> Result<(), WinError>,
    {
        if width == 0 || height == 0 {
            return Err(WinError::InvalidArgument(format!(
                "bitmap dimensions must be positive, got {width}x{height}"
            )));
        }

        let wic_bitmap = unsafe {
            self.wic_factory.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnDemand,
            )
        }
        .map_err(|err| WinError::api("IWICImagingFactory::CreateBitmap", err))?;

        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };

        let rt = unsafe {
            self.d2d_factory
                .CreateWicBitmapRenderTarget(&wic_bitmap, &rt_props)
        }
        .map_err(|err| WinError::api("ID2D1Factory::CreateWicBitmapRenderTarget", err))?;

        unsafe {
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            // Grayscale text antialiasing preserves true per-pixel alpha without ClearType color fringes.
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }

        let draw_result = draw(&rt, self);
        let end_result = unsafe { rt.EndDraw(None, None) }
            .map_err(|err| WinError::api("ID2D1RenderTarget::EndDraw", err));

        draw_result?;
        end_result?;

        let stride = width
            .checked_mul(4)
            .ok_or_else(|| WinError::InvalidArgument("bitmap stride overflow".to_string()))?;
        let byte_len = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| WinError::InvalidArgument("bitmap size overflow".to_string()))?;
        let mut pixels = vec![0u8; byte_len];

        unsafe { wic_bitmap.CopyPixels(ptr::null(), stride, &mut pixels) }
            .map_err(|err| WinError::api("IWICBitmap::CopyPixels", err))?;

        Ok(BgraBitmap {
            width,
            height,
            pixels,
        })
    }

    /// Create a solid-color Direct2D brush on `rt`.
    pub fn solid_brush(
        &self,
        rt: &ID2D1RenderTarget,
        rgb: (u8, u8, u8),
        alpha: f32,
    ) -> Result<ID2D1SolidColorBrush, WinError> {
        let color = d2d_color(rgb, alpha);
        unsafe { rt.CreateSolidColorBrush(&color, None) }
            .map_err(|err| WinError::api("ID2D1RenderTarget::CreateSolidColorBrush", err))
    }

    /// Create a DirectWrite text format for the given family, pixel size, weight, and alignment.
    pub fn text_format(
        &self,
        family: &str,
        size_px: f32,
        weight: DWRITE_FONT_WEIGHT,
        style: DWRITE_FONT_STYLE,
        text_align: DWRITE_TEXT_ALIGNMENT,
        paragraph_align: DWRITE_PARAGRAPH_ALIGNMENT,
    ) -> Result<IDWriteTextFormat, WinError> {
        let family_w = to_wide_null(family);
        let locale_w = to_wide_null("en-US");
        let fmt = unsafe {
            self.dwrite_factory.CreateTextFormat(
                PCWSTR(family_w.as_ptr()),
                None,
                weight,
                style,
                DWRITE_FONT_STRETCH_NORMAL,
                size_px.max(1.0),
                PCWSTR(locale_w.as_ptr()),
            )
        }
        .map_err(|err| WinError::api("IDWriteFactory::CreateTextFormat", err))?;

        unsafe {
            fmt.SetTextAlignment(text_align)
                .map_err(|err| WinError::api("IDWriteTextFormat::SetTextAlignment", err))?;
            fmt.SetParagraphAlignment(paragraph_align)
                .map_err(|err| WinError::api("IDWriteTextFormat::SetParagraphAlignment", err))?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)
                .map_err(|err| WinError::api("IDWriteTextFormat::SetWordWrapping", err))?;
        }
        Ok(fmt)
    }

    /// Create a DirectWrite text format with default normal style.
    pub fn ui_text_format(
        &self,
        size_px: f32,
        weight: DWRITE_FONT_WEIGHT,
        text_align: DWRITE_TEXT_ALIGNMENT,
        paragraph_align: DWRITE_PARAGRAPH_ALIGNMENT,
    ) -> Result<IDWriteTextFormat, WinError> {
        self.text_format(
            "Segoe UI",
            size_px,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            text_align,
            paragraph_align,
        )
    }

    /// Measure the rendered `(width, height)` in pixels of `text` with `format`.
    pub fn measure_text(
        &self,
        text: &str,
        format: &IDWriteTextFormat,
        max_width: f32,
        max_height: f32,
    ) -> Result<(f32, f32), WinError> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let layout: IDWriteTextLayout = unsafe {
            self.dwrite_factory
                .CreateTextLayout(&wide, format, max_width, max_height)
        }
        .map_err(|err| WinError::api("IDWriteFactory::CreateTextLayout", err))?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut metrics) }
            .map_err(|err| WinError::api("IDWriteTextLayout::GetMetrics", err))?;
        Ok((metrics.widthIncludingTrailingWhitespace, metrics.height))
    }

    /// Return the width of `text` in the normal Windows font at this size.
    pub fn ui_text_width(&self, text: &str, size_px: f32) -> Result<f32, WinError> {
        let format = self.ui_text_format(
            size_px,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        )?;
        let (width, _) = self.measure_text(text, &format, 4096.0, 4096.0)?;
        Ok(width)
    }

    /// Draw a single string inside `rect` using `format` and `brush`.
    pub fn draw_text(
        &self,
        rt: &ID2D1RenderTarget,
        text: &str,
        format: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        brush: &ID2D1SolidColorBrush,
    ) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            rt.DrawText(
                &wide,
                format,
                &rect,
                brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// Draw Claude's procedural 11-ray starburst mark inside the square `(x, y, size, size)`.
    pub fn draw_claude_starburst(
        &self,
        rt: &ID2D1RenderTarget,
        x: f32,
        y: f32,
        size: f32,
        rgb: (u8, u8, u8),
        alpha: f32,
    ) -> Result<(), WinError> {
        if size <= 0.0 {
            return Ok(());
        }
        let geometry = unsafe { self.d2d_factory.CreatePathGeometry() }
            .map_err(|err| WinError::api("CreatePathGeometry(ClaudeStarburst)", err))?;
        let sink = unsafe { geometry.Open() }
            .map_err(|err| WinError::api("ID2D1PathGeometry::Open", err))?;
        // The rays overlap near the center. The default fill mode would cut holes there.
        unsafe { sink.SetFillMode(D2D1_FILL_MODE_WINDING) };

        let cx = x + size * 0.5;
        let cy = y + size * 0.5;

        for idx in 0..CLAUDE_RAY_COUNT {
            let angle = TAU * (idx as f32) / (CLAUDE_RAY_COUNT as f32) - FRAC_PI_2;
            let (sin_a, cos_a) = angle.sin_cos();
            let (across_x, across_y) = (-sin_a, cos_a);

            let corner = |radius: f32, half_w: f32, side: f32| {
                let mut p = D2D1_ELLIPSE::default().point;
                p.X = cx + cos_a * size * radius + across_x * size * half_w * side;
                p.Y = cy + sin_a * size * radius + across_y * size * half_w * side;
                p
            };

            let p0 = corner(CLAUDE_RAY_INNER_RADIUS, CLAUDE_RAY_INNER_HALF_WIDTH, 1.0);
            let p1 = corner(CLAUDE_RAY_OUTER_RADIUS, CLAUDE_RAY_OUTER_HALF_WIDTH, 1.0);
            let p2 = corner(CLAUDE_RAY_OUTER_RADIUS, CLAUDE_RAY_OUTER_HALF_WIDTH, -1.0);
            let p3 = corner(CLAUDE_RAY_INNER_RADIUS, CLAUDE_RAY_INNER_HALF_WIDTH, -1.0);

            unsafe {
                sink.BeginFigure(p0, D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLine(p1);
                sink.AddLine(p2);
                sink.AddLine(p3);
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            }
        }

        unsafe { sink.Close() }.map_err(|err| WinError::api("ID2D1GeometrySink::Close", err))?;
        let brush = self.solid_brush(rt, rgb, alpha)?;
        unsafe { rt.FillGeometry(&geometry, &brush, None) };
        Ok(())
    }

    /// Draw Gemini's four-point spark inside the square `(x, y, size, size)`.
    pub fn draw_gemini_spark(
        &self,
        rt: &ID2D1RenderTarget,
        x: f32,
        y: f32,
        size: f32,
        rgb: (u8, u8, u8),
        alpha: f32,
    ) -> Result<(), WinError> {
        if size <= 0.0 {
            return Ok(());
        }
        let geometry = unsafe { self.d2d_factory.CreatePathGeometry() }
            .map_err(|err| WinError::api("CreatePathGeometry(GeminiSpark)", err))?;
        let sink = unsafe { geometry.Open() }
            .map_err(|err| WinError::api("ID2D1PathGeometry::Open", err))?;

        let at =
            |right: f32, down: f32| d2d_point!(x + size * (0.5 + right), y + size * (0.5 + down));
        // Clockwise from the top point. Each side curves toward the center.
        let (tip, curve) = (GEMINI_POINT_RADIUS, GEMINI_CURVE_RADIUS);
        let sides = [
            (at(curve, -curve), at(tip, 0.0)),
            (at(curve, curve), at(0.0, tip)),
            (at(-curve, curve), at(-tip, 0.0)),
            (at(-curve, -curve), at(0.0, -tip)),
        ];
        unsafe {
            sink.BeginFigure(at(0.0, -tip), D2D1_FIGURE_BEGIN_FILLED);
            for (point1, point2) in sides {
                sink.AddQuadraticBezier(&D2D1_QUADRATIC_BEZIER_SEGMENT { point1, point2 });
            }
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()
        }
        .map_err(|err| WinError::api("ID2D1GeometrySink::Close", err))?;
        let brush = self.solid_brush(rt, rgb, alpha)?;
        unsafe { rt.FillGeometry(&geometry, &brush, None) };
        Ok(())
    }

    /// Draw Codex's blossom mark from the embedded PNG mask resampled in coverage space and tinted to `rgb`.
    pub fn draw_codex_glyph(
        &self,
        rt: &ID2D1RenderTarget,
        x: f32,
        y: f32,
        size: u32,
        rgb: (u8, u8, u8),
        alpha: f32,
    ) -> Result<(), WinError> {
        if size == 0 {
            return Ok(());
        }
        let mask = codex_source_mask()?;
        let resampled = resample_alpha_mask(mask, size, size);
        let bgra = tint_mask_to_premultiplied_bgra(&resampled, rgb);

        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let d2d_size = windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
            width: size,
            height: size,
        };
        let bitmap: ID2D1Bitmap = unsafe {
            rt.CreateBitmap(
                d2d_size,
                Some(bgra.as_ptr().cast::<c_void>()),
                size * 4,
                &props,
            )
        }
        .map_err(|err| WinError::api("ID2D1RenderTarget::CreateBitmap(CodexGlyph)", err))?;

        let dest = D2D_RECT_F {
            left: x.round(),
            top: y.round(),
            right: x.round() + size as f32,
            bottom: y.round() + size as f32,
        };
        unsafe {
            rt.DrawBitmap(
                &bitmap,
                Some(&dest),
                alpha,
                D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
            );
        }
        Ok(())
    }

    /// Draw the mark for `provider` inside `(x, y, size, size)` tinted to `rgb`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_provider_glyph(
        &self,
        rt: &ID2D1RenderTarget,
        provider: ProviderId,
        x: f32,
        y: f32,
        size: u32,
        rgb: (u8, u8, u8),
        alpha: f32,
    ) -> Result<(), WinError> {
        match provider {
            ProviderId::Claude => self.draw_claude_starburst(rt, x, y, size as f32, rgb, alpha),
            ProviderId::Codex => self.draw_codex_glyph(rt, x, y, size, rgb, alpha),
            ProviderId::Gemini => self.draw_gemini_spark(rt, x, y, size as f32, rgb, alpha),
        }
    }

    /// Render a standalone square bitmap containing one provider's mark at `size` pixels.
    pub fn render_provider_glyph(
        &self,
        provider: ProviderId,
        size: u32,
        rgb: (u8, u8, u8),
    ) -> Result<BgraBitmap, WinError> {
        self.render_bgra(size, size, |rt, renderer| {
            renderer.draw_provider_glyph(rt, provider, 0.0, 0.0, size, rgb, 1.0)
        })
    }
}

/// Push a premultiplied BGRA bitmap into a `WS_EX_LAYERED` window via `UpdateLayeredWindow`.
///
/// Allocates a temporary top-down 32bpp DIB section, copies `bitmap.pixels`, calls
/// `UpdateLayeredWindow`, and deterministically releases all GDI handles before returning.
pub fn push_layered_bgra(
    hwnd: HWND,
    bitmap: &BgraBitmap,
    dest_pos: Option<(i32, i32)>,
) -> Result<(), WinError> {
    if bitmap.width == 0 || bitmap.height == 0 {
        return Err(WinError::InvalidArgument(
            "cannot push empty bitmap to layered window".to_string(),
        ));
    }

    let expected_bytes = (bitmap.width as usize) * (bitmap.height as usize) * 4;
    if bitmap.pixels.len() != expected_bytes {
        return Err(WinError::InvalidArgument(format!(
            "bitmap pixel length mismatch: expected {expected_bytes}, got {}",
            bitmap.pixels.len()
        )));
    }

    let screen_dc = unsafe { GetDC(None) };
    if screen_dc.is_invalid() {
        return Err(WinError::last_os("GetDC(screen)"));
    }

    let mem_dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
    if mem_dc.is_invalid() {
        unsafe {
            let _ = ReleaseDC(None, screen_dc);
        }
        return Err(WinError::last_os("CreateCompatibleDC"));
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

    let mut bits_ptr: *mut c_void = ptr::null_mut();
    let dib =
        unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) };

    let result = match dib {
        Ok(hbmp) if !hbmp.is_invalid() && !bits_ptr.is_null() => {
            let prev = unsafe { SelectObject(mem_dc, hbmp.into()) };
            unsafe {
                ptr::copy_nonoverlapping(
                    bitmap.pixels.as_ptr(),
                    bits_ptr.cast::<u8>(),
                    expected_bytes,
                );
            }

            let dst_pt = dest_pos.map(|(x, y)| POINT { x, y });
            let size = SIZE {
                cx: bitmap.width as i32,
                cy: bitmap.height as i32,
            };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            let ulw_res = unsafe {
                UpdateLayeredWindow(
                    hwnd,
                    Some(screen_dc),
                    dst_pt.as_ref().map(|p| p as *const POINT),
                    Some(&size),
                    Some(mem_dc),
                    Some(&src_pt),
                    windows::Win32::Foundation::COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
            }
            .map_err(|err| WinError::api("UpdateLayeredWindow", err));

            unsafe {
                SelectObject(mem_dc, prev);
                let _ = DeleteObject(hbmp.into());
            }
            ulw_res
        }
        Ok(hbmp) => {
            if !hbmp.is_invalid() {
                unsafe {
                    let _ = DeleteObject(hbmp.into());
                }
            }
            Err(WinError::last_os("CreateDIBSection(null bits)"))
        }
        Err(err) => Err(WinError::api("CreateDIBSection", err)),
    };

    unsafe {
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
    result
}
