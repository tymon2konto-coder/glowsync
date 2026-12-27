//! USB HID transport for the Robobloq SyncLight controller (1A86:FE07).

pub mod hid;

pub use hid::{DeviceHandle, HidDeviceInfo, enumerate, pick_lighting_interface};
