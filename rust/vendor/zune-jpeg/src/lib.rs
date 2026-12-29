//! A JPEG decoder that decodes nothing: each image is an ordinary "unsupported" error.

use std::marker::PhantomData;

pub use zune_core;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;

use crate::errors::DecodeErrors;

pub mod errors {
    use std::fmt;

    /// Why an image was not decoded. `image` matches the first two by name.
    #[derive(Debug)]
    pub enum DecodeErrors {
        Unsupported(&'static str),
        LargeDimensions(usize),
        Format(&'static str),
    }

    impl fmt::Display for DecodeErrors {
        /// Write the error as its debug text.
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "{self:?}")
        }
    }

    impl std::error::Error for DecodeErrors {}
}

/// The error that every decoding call returns.
const NOT_IN_THIS_BUILD: DecodeErrors =
    DecodeErrors::Unsupported("this build has no JPEG decoder");

/// The size of an image. No image is ever decoded, so there is never one of these.
pub struct ImageInfo {
    pub width: u16,
    pub height: u16,
}

/// The decoder that `image` and `resvg` create.
pub struct JpegDecoder<T> {
    options: DecoderOptions,
    reader: PhantomData<T>,
}

impl<T> JpegDecoder<T> {
    /// Make a decoder. The reader is dropped, because nothing reads it.
    pub fn new_with_options(_reader: T, options: DecoderOptions) -> Self {
        Self {
            options,
            reader: PhantomData,
        }
    }

    /// Always fails. Callers stop here.
    pub fn decode_headers(&mut self) -> Result<(), DecodeErrors> {
        Err(NOT_IN_THIS_BUILD)
    }

    /// Always fails.
    pub fn decode(&mut self) -> Result<Vec<u8>, DecodeErrors> {
        Err(NOT_IN_THIS_BUILD)
    }

    /// Always fails.
    pub fn decode_into(&mut self, _output: &mut [u8]) -> Result<(), DecodeErrors> {
        Err(NOT_IN_THIS_BUILD)
    }

    /// The options the decoder was made with.
    pub fn options(&self) -> &DecoderOptions {
        &self.options
    }

    /// Replace the options.
    pub fn set_options(&mut self, options: DecoderOptions) {
        self.options = options;
    }

    /// Nothing, because no header is read.
    pub fn dimensions(&self) -> Option<(usize, usize)> {
        None
    }

    /// Nothing, because no header is read.
    pub fn info(&self) -> Option<ImageInfo> {
        None
    }

    /// Nothing, because no header is read.
    pub fn input_colorspace(&self) -> Option<ColorSpace> {
        None
    }

    /// Nothing, because no header is read.
    pub fn output_colorspace(&self) -> Option<ColorSpace> {
        None
    }

    /// Nothing, because no header is read.
    pub fn icc_profile(&self) -> Option<Vec<u8>> {
        None
    }

    /// Nothing, because no header is read.
    pub fn exif(&self) -> Option<&Vec<u8>> {
        None
    }

    /// Nothing, because no header is read.
    pub fn xmp(&self) -> Option<&Vec<u8>> {
        None
    }

    /// Nothing, because no header is read.
    pub fn iptc(&self) -> Option<&Vec<u8>> {
        None
    }
}
