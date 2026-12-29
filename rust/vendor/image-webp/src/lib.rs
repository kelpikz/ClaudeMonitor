//! A WebP decoder that decodes nothing: no decoder can be made.

use std::convert::Infallible;
use std::marker::PhantomData;

/// The error that every image gives.
#[derive(Debug)]
pub struct DecodingError;

/// A decoder that cannot exist: `Infallible` has no value.
pub struct WebPDecoder<R> {
    never: Infallible,
    reader: PhantomData<R>,
}

impl<R> WebPDecoder<R> {
    /// Always fails. Callers stop here.
    pub fn new(_reader: R) -> Result<Self, DecodingError> {
        Err(DecodingError)
    }

    /// Cannot be reached.
    pub fn output_buffer_size(&self) -> Option<usize> {
        match self.never {}
    }

    /// Cannot be reached.
    pub fn read_image(&mut self, _output: &mut [u8]) -> Result<(), DecodingError> {
        match self.never {}
    }

    /// Cannot be reached.
    pub fn dimensions(&self) -> (u32, u32) {
        match self.never {}
    }

    /// Cannot be reached.
    pub fn has_alpha(&self) -> bool {
        match self.never {}
    }
}
