//! Embedded application window icon decoding for the Slint Settings window.

use claudemonitor_win::d2d::RgbaBitmap;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Embedded 64×64 RGBA PNG of the ClaudeMonitor application icon.
pub const APP_ICON_PNG_BYTES: &[u8] = include_bytes!("../../../assets/app_icon.png");

/// Decode raw PNG bytes into a straight-alpha [`RgbaBitmap`].
pub fn decode_app_icon_rgba(bytes: &[u8]) -> Result<RgbaBitmap, String> {
    if bytes.is_empty() {
        return Err("PNG icon payload is empty".to_string());
    }

    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("failed to read PNG header: {err}"))?;

    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG output buffer size overflow".to_string())?;
    let mut raw = vec![0u8; buffer_size];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|err| format!("failed to decode PNG frame: {err}"))?;
    if info.width == 0 || info.height == 0 {
        return Err("PNG icon dimensions must be positive".to_string());
    }

    let frame = &raw[..info.buffer_size()];
    let pixel_count = (info.width as usize) * (info.height as usize);
    let mut pixels = Vec::with_capacity(pixel_count * 4);
    match info.color_type {
        png::ColorType::Rgba => pixels.extend_from_slice(frame),
        png::ColorType::Rgb => {
            for rgb in frame.as_chunks::<3>().0 {
                pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for ga in frame.as_chunks::<2>().0 {
                pixels.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in frame {
                pixels.extend_from_slice(&[g, g, g, 255]);
            }
        }
        other => return Err(format!("unsupported PNG color type: {other:?}")),
    }

    Ok(RgbaBitmap {
        width: info.width,
        height: info.height,
        pixels,
    })
}

/// Decode the embedded application icon into a Slint [`Image`] for the Settings window.
pub fn application_slint_icon() -> Option<Image> {
    match decode_app_icon_rgba(APP_ICON_PNG_BYTES) {
        Ok(bitmap) => {
            let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &bitmap.pixels,
                bitmap.width,
                bitmap.height,
            );
            Some(Image::from_rgba8(buffer))
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to decode embedded application icon");
            None
        }
    }
}
