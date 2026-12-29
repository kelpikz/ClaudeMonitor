//! A GIF decoder that decodes nothing: no decoder can be made.

use std::convert::Infallible;

/// The error that every image gives.
#[derive(Debug)]
pub struct DecodingError;

/// The pixel layout a caller can ask for.
pub enum ColorOutput {
    RGBA,
}

/// One picture of an animation.
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub buffer: Vec<u8>,
}

/// A decoder that cannot exist: `Infallible` has no value.
pub struct Decoder {
    never: Infallible,
}

impl Decoder {
    /// Cannot be reached.
    pub fn read_next_frame(&mut self) -> Result<Option<&Frame>, DecodingError> {
        match self.never {}
    }
}

/// How to decode an image. Nothing is stored, because no image is decoded.
#[derive(Default)]
pub struct DecodeOptions;

impl DecodeOptions {
    /// Make the options.
    pub fn new() -> Self {
        Self
    }

    /// Ignore the pixel layout.
    pub fn set_color_output(&mut self, _color: ColorOutput) {}

    /// Always fails. Callers stop here.
    pub fn read_info<R>(self, _reader: R) -> Result<Decoder, DecodingError> {
        Err(DecodingError)
    }
}
