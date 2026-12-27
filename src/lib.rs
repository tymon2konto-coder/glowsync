//! GlowSync: direct control of Robobloq SyncLight / DX Light USB LED controllers.
//!
//! The protocol module is pure (no I/O) so it can be unit-tested against
//! captured frames. The device module owns the USB HID transport.

pub mod calibration;
pub mod color;
pub mod config;
pub mod device;
pub mod pipeline;
pub mod protocol;
pub mod sampling;
