//! Shared error type for Windows API, Direct2D, DirectWrite, WIC, and PNG operations.

use claudemonitor_core::models::SurfaceFailureReason;
use thiserror::Error;

/// Typed failure returned by native Windows and rendering helpers.
#[derive(Debug, Error)]
pub enum WinError {
    /// A Win32, COM, Direct2D, DirectWrite, or WIC call failed.
    #[error("{context}: {source}")]
    Api {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },

    /// An operation failed with a descriptive message not tied to an HRESULT.
    #[error("{0}")]
    Message(String),

    /// Invalid input dimensions or parameters were supplied.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

impl WinError {
    /// Wrap a `windows::core::Error` with an operation context label.
    pub fn api(context: &'static str, source: windows::core::Error) -> Self {
        Self::Api { context, source }
    }

    /// Capture the calling thread's Win32 `GetLastError()` with context.
    pub fn last_os(context: &'static str) -> Self {
        Self::Api {
            context,
            source: windows::core::Error::from_thread(),
        }
    }

    /// Convert a rendering failure into a `SurfaceFailureReason::RenderFailed`.
    pub fn into_render_failure(self) -> SurfaceFailureReason {
        SurfaceFailureReason::RenderFailed(self.to_string())
    }

    /// Convert a window/shell failure into a `SurfaceFailureReason::WindowUnavailable`.
    pub fn into_window_unavailable(self) -> SurfaceFailureReason {
        SurfaceFailureReason::WindowUnavailable(self.to_string())
    }
}
