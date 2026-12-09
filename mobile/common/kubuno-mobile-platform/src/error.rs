/// Why a platform service call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    /// The device or the shell cannot do this (no implementation installed, or the OS offers no way without native
    /// glue). The message says what is missing; the app shows it as "not available".
    #[error("not supported on this device: {0}")]
    Unsupported(&'static str),
    /// The user dismissed the system UI (picker, share sheet, permission prompt).
    #[error("cancelled by the user")]
    Cancelled,
    /// A permission was refused (notifications, storage).
    #[error("permission denied: {0}")]
    PermissionDenied(&'static str),
    /// The argument was refused before reaching the OS (bad file name, empty list...).
    #[error("invalid request: {0}")]
    Invalid(String),
    /// The OS call failed (the message is for logs, never for the user as is).
    #[error("platform call failed: {0}")]
    Failed(String),
}
