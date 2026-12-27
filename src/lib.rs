//! GlowSync: direct control of Robobloq SyncLight / DX Light USB LED controllers.
//!
//! Modules:
//! * [`protocol`] – pure frame encoding/decoding (RB and SC frames), no I/O.
//! * [`device`] – USB HID transport for 1A86:FE07.
//! * [`color`] – sRGB transfer functions, 3x3 matrices, CIE xy helpers.
//! * [`calibration`] – white balance, colour correction matrix, LED gamma.
//! * [`sampling`] – LED layout -> screen zones.
//! * [`pipeline`] – per-frame linear-light processing, smoothing, quantising.
//! * [`config`] – TOML settings.
//! * [`autostart`] – per-user Windows startup entry (Windows).
//! * [`capture`] – DXGI Desktop Duplication with GPU downscale (Windows).
//! * [`engine`] – capture/sender threads and their shared state (Windows).
//! * [`ui`] – egui settings window and tray icon (Windows).

pub mod calibration;
#[cfg(windows)]
pub mod auto;
#[cfg(windows)]
pub mod autostart;
#[cfg(windows)]
pub mod capture;
pub mod color;
pub mod config;
pub mod device;
#[cfg(windows)]
pub mod engine;
pub mod pipeline;
pub mod protocol;
pub mod sampling;
#[cfg(windows)]
pub mod ui;
