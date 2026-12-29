//! The image formats that the settings window can load. The theme icons are SVG, and SVG and PNG
//! must work. JPEG, WebP, and GIF decoders are left out of the build (see `vendor/`): such an image must
//! fail as an ordinary error, never as a panic.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// A grey JPEG image of one pixel.
const ONE_PIXEL_JPEG: &[u8] = include_bytes!("one_pixel.jpg");

/// A PNG image of one white pixel.
const ONE_PIXEL_PNG: &[u8] = include_bytes!("one_pixel.png");

/// Write `bytes` to a file called `file_name` and load it the way the settings window loads files.
fn load_image_file(file_name: &str, bytes: &[u8]) -> Result<Image, slint::LoadImageError> {
    let folder = tempfile::tempdir().expect("create a temporary folder");
    let path = folder.path().join(file_name);
    std::fs::write(&path, bytes).expect("write the image file");
    Image::load_from_path(&path)
}

/// Draw an SVG image at its own size.
fn draw_svg(svg: &str) -> SharedPixelBuffer<Rgba8Pixel> {
    Image::load_from_svg_data(svg.as_bytes())
        .expect("parse the SVG")
        .to_rgba8()
        .expect("draw the SVG")
}

#[test]
fn a_png_file_loads() {
    let image = load_image_file("one.png", ONE_PIXEL_PNG).expect("load the PNG");
    assert_eq!((image.size().width, image.size().height), (1, 1));
}

#[test]
fn an_svg_icon_is_drawn() {
    let pixels = draw_svg(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><path d="M0 0h2v2H0z" fill="#ff0000"/></svg>"##,
    );
    assert_eq!(pixels.as_slice()[0], Rgba8Pixel::new(255, 0, 0, 255));
}

#[test]
fn a_jpeg_file_is_an_error() {
    assert!(load_image_file("one.jpg", ONE_PIXEL_JPEG).is_err());
}

#[test]
fn a_webp_image_inside_an_svg_is_left_out() {
    // A lossless WebP image of one opaque red pixel.
    let pixels = draw_svg(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1"><image width="1" height="1" xlink:href="data:image/webp;base64,UklGRhwAAABXRUJQVlA4TA8AAAAvAAAAAAcQ/Y/+ByKi/wEA"/></svg>"#,
    );
    assert_eq!(pixels.as_slice()[0].a, 0);
}

#[test]
fn a_gif_image_inside_an_svg_is_left_out() {
    // A GIF image of one opaque red pixel.
    let pixels = draw_svg(
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="1" height="1"><image width="1" height="1" xlink:href="data:image/gif;base64,R0lGODdhAQABAIEAAP8AAAAAAAAAAAAAACwAAAAAAQABAAAIBAABBAQAOw=="/></svg>"#,
    );
    assert_eq!(pixels.as_slice()[0].a, 0);
}
