//! The portable stand-in for the Windows spooler layer (`native.rs`): off Windows there is no
//! winspool, no DEVMODE and no printer-capability query, so every call answers "no printer" and the
//! page falls back to its nominal size. Printing itself (and the rasterised preview) comes with the
//! PDF backend (PORTABLE-DESKTOP.md 4.9, milestone M5). The model, the settings and the events build
//! and run on every OS; only the output is missing.
//!
//! The crate-internal API matches the one the model and the settings call cross-platform; the
//! Windows-only entry points (`Printer`, `owner_window`, `to_hglobal`, ...) are not here, because the
//! code that uses them (the system dialogs, the XPS job) is Windows only.

use crate::settings::{PageSettings, PaperSize, PaperSource, PrinterResolution, PrinterSettings};
use crate::PrintError;

// The `GetDeviceCaps`/`DeviceCapabilities` indices the settings ask for; kept so `settings.rs`
// compiles unchanged. Off Windows the capability query always answers 0 (not supported).
pub(crate) const DC_DUPLEX: u16 = 7;
pub(crate) const DC_COPIES: u16 = 18;
pub(crate) const DC_COLORDEVICE: u16 = 32;

/// No printer is enumerated off Windows.
pub(crate) fn installed_printers() -> Vec<String> {
    Vec::new()
}

/// No default printer off Windows.
pub(crate) fn default_printer() -> Option<String> {
    None
}

/// Every capability answers 0 (not supported) off Windows.
pub(crate) fn capability(_name: &str, _capability: u16) -> i32 {
    0
}

/// No paper sizes are known without a driver.
pub(crate) fn paper_sizes(_name: &str) -> Vec<PaperSize> {
    Vec::new()
}

/// No paper sources are known without a driver.
pub(crate) fn paper_sources(_name: &str) -> Vec<PaperSource> {
    Vec::new()
}

/// No resolutions are known without a driver.
pub(crate) fn resolutions(_name: &str) -> Vec<PrinterResolution> {
    Vec::new()
}

/// The driver's settings for a printer: an opaque DEVMODE on Windows, an empty marker off Windows. It
/// still exists so [`PrinterSettings`] keeps the same shape; off Windows it is never built (every
/// `for_printer`/`with_settings` call returns an error, so the option stays `None`), so `read_page`
/// and `with_settings` are only ever referenced, never run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DevMode;

impl DevMode {
    /// Always an error off Windows (no driver to read a DEVMODE from).
    pub(crate) fn for_printer(name: &str, _base: Option<&DevMode>) -> Result<Self, PrintError> {
        Err(PrintError::InvalidPrinter(format!("{name} (printer drivers are not available on this OS yet, PORTABLE-DESKTOP.md M5)")))
    }

    /// Always an error off Windows.
    pub(crate) fn with_settings(&self, name: &str, _page: &PageSettings, _printer: &PrinterSettings) -> Result<Self, PrintError> {
        Err(PrintError::InvalidPrinter(format!("{name} (no printer driver on this OS yet, PORTABLE-DESKTOP.md M5)")))
    }

    /// Nothing to read off Windows (never reached: no `DevMode` is ever built here).
    pub(crate) fn read_page(&self, _page: &mut PageSettings, _sizes: &[PaperSize]) {}
}

/// A page's physical metrics; the only portable part of the Windows `native.rs` (same fields and the
/// nominal fallback), so the model computes the nominal page on every OS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PageMetrics {
    pub dpi_x: f32,
    pub dpi_y: f32,
    pub physical_width: f32,
    pub physical_height: f32,
    pub offset_x: f32,
    pub offset_y: f32,
    pub printable_width: f32,
    pub printable_height: f32,
}

impl PageMetrics {
    /// A page of `width` x `height` hundredths of an inch without hard margins (at 600 dpi), for a
    /// printer that could not be asked - which, off Windows, is always.
    pub(crate) fn nominal(width: f32, height: f32) -> Self {
        let k = 6.0;
        Self { dpi_x: 600.0, dpi_y: 600.0, physical_width: width * k, physical_height: height * k, offset_x: 0.0, offset_y: 0.0, printable_width: width * k, printable_height: height * k }
    }

    /// The physical page in hundredths of an inch.
    pub(crate) fn page_hundredths(&self) -> (f32, f32) {
        (self.physical_width / self.dpi_x * 100.0, self.physical_height / self.dpi_y * 100.0)
    }
}

/// Always an error off Windows (no device context to query).
pub(crate) fn page_metrics(name: &str, _devmode: &DevMode) -> Result<PageMetrics, PrintError> {
    Err(PrintError::InvalidPrinter(format!("{name} (no printer driver on this OS yet, PORTABLE-DESKTOP.md M5)")))
}

/// Whether the user's UI language is French (the texts of the preview dialog): the POSIX locale
/// variables off Windows (`LC_ALL`, `LC_MESSAGES`, `LANG`), as `kubuno-desktop-resources` reads them.
pub(crate) fn ui_is_french() -> bool {
    ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"].iter().any(|name| std::env::var(name).is_ok_and(|v| v.to_ascii_lowercase().starts_with("fr")))
}
