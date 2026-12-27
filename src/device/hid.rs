//! HID transport for the Robobloq controller.
//!
//! On Windows the controller enumerates as a composite device with two HID
//! interfaces under the same VID/PID: interface 0 is the vendor-defined
//! lighting interface (usage page 0xFF00, usage 1, 64-byte input and output
//! reports), interface 1 is a keyboard and never receives lighting frames.
//! We always select the lighting interface by its usage page and usage.

use std::ffi::CString;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use hidapi::{HidApi, HidDevice};

use crate::protocol::{
    self, DeviceInfo, MAX_LEDS, PRODUCT_ID, REPORT_SIZE, USAGE, USAGE_PAGE, VENDOR_ID,
};

/// One HID interface of a matching USB device.
#[derive(Debug, Clone)]
pub struct HidDeviceInfo {
    pub path: CString,
    pub vendor_id: u16,
    pub product_id: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub interface_number: i32,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
}

impl HidDeviceInfo {
    /// True for the vendor lighting interface that accepts protocol frames.
    pub fn is_lighting_interface(&self) -> bool {
        self.usage_page == USAGE_PAGE && self.usage == USAGE && self.interface_number != 1
    }
}

/// List every HID interface whose VID/PID matches the Robobloq controller.
pub fn enumerate(api: &HidApi) -> Vec<HidDeviceInfo> {
    api.device_list()
        .filter(|d| d.vendor_id() == VENDOR_ID && d.product_id() == PRODUCT_ID)
        .map(|d| HidDeviceInfo {
            path: d.path().to_owned(),
            vendor_id: d.vendor_id(),
            product_id: d.product_id(),
            usage_page: d.usage_page(),
            usage: d.usage(),
            interface_number: d.interface_number(),
            manufacturer: d.manufacturer_string().map(str::to_owned),
            product: d.product_string().map(str::to_owned),
            serial: d.serial_number().map(str::to_owned),
        })
        .collect()
}

/// Pick the lighting interface from an enumerated list.
pub fn pick_lighting_interface(devices: &[HidDeviceInfo]) -> Option<&HidDeviceInfo> {
    devices
        .iter()
        .find(|d| d.is_lighting_interface())
        .or_else(|| devices.iter().find(|d| d.interface_number == 0))
}

/// Open controller handle with framing helpers.
pub struct DeviceHandle {
    dev: HidDevice,
    pub info: HidDeviceInfo,
    ids: protocol::MessageIds,
    frame: Vec<u8>,
    inter_report_delay: Duration,
}

impl DeviceHandle {
    /// Open the lighting interface. Does not send anything to the device.
    pub fn open(api: &HidApi, info: &HidDeviceInfo) -> Result<Self> {
        let dev = api
            .open_path(&info.path)
            .with_context(|| format!("cannot open HID interface {}", info.path.to_string_lossy()))?;
        Ok(Self {
            dev,
            info: info.clone(),
            ids: protocol::MessageIds::default(),
            frame: Vec::with_capacity(1300),
            inter_report_delay: Duration::ZERO,
        })
    }

    /// Delay inserted between continuation reports of one frame.
    /// 0 = send reports back-to-back (default, validated on the local strip).
    pub fn set_inter_report_delay(&mut self, delay: Duration) {
        self.inter_report_delay = delay;
    }

    /// Write one raw frame as one or more 65-byte output reports.
    /// Returns the number of reports written.
    pub fn send_raw(&self, frame: &[u8]) -> Result<usize> {
        let reports = protocol::reports(frame);
        let count = reports.len();
        for (i, report) in reports.iter().enumerate() {
            let written = self.dev.write(report)?;
            if written != REPORT_SIZE + 1 {
                bail!("short HID write: {written} of {} bytes", REPORT_SIZE + 1);
            }
            if i + 1 < count && !self.inter_report_delay.is_zero() {
                std::thread::sleep(self.inter_report_delay);
            }
        }
        Ok(count)
    }

    /// Send `RB` command and return the message id used.
    pub fn send_rb(&mut self, action: u8, payload: &[u8]) -> Result<u8> {
        let id = self.ids.next();
        let frame = protocol::rb_frame(id, action, payload);
        self.send_raw(&frame)?;
        Ok(id)
    }

    /// Read one input report (without the report id byte) with a timeout.
    /// Returns 0 on timeout, or the number of bytes received.
    pub fn read_reply(&self, buf: &mut [u8], timeout_ms: i32) -> Result<usize> {
        match self.dev.read_timeout(buf, timeout_ms) {
            Ok(n) => Ok(n),
            Err(e) => Err(anyhow!("HID read failed: {e}")),
        }
    }

    /// Query `readDeviceInfo` (0x82). Replies are read until one carries the
    /// request's message id, so stale queued replies are skipped.
    pub fn query_device_info(&mut self) -> Result<DeviceInfo> {
        let id = self.ids.next();
        let frame = protocol::read_device_info_frame(id);
        self.send_raw(&frame)?;

        let deadline = Instant::now() + Duration::from_millis(600);
        let mut buf = [0u8; REPORT_SIZE];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("no reply to readDeviceInfo (0x82) within 600 ms");
            }
            match self.dev.read_timeout(&mut buf, left.as_millis().max(1) as i32) {
                Ok(n) if n > 0 => {
                    if let Some(info) = protocol::parse_device_info(&buf[..n], Some(id)) {
                        return Ok(info);
                    }
                }
                Ok(_) => {}
                Err(e) => return Err(anyhow!("HID read failed: {e}")),
            }
        }
    }

    /// Set the controller's global brightness register (0x87, 5..=255).
    /// GlowSync keeps this at 255 and scales brightness in software, so the
    /// colour calibration stays valid at every brightness.
    pub fn set_brightness(&mut self, value: u8) -> Result<()> {
        let id = self.ids.next();
        let frame = protocol::set_brightness_frame(id, value);
        self.send_raw(&frame)?;
        Ok(())
    }

    /// Stop any built-in controller effect (0x97) so streamed frames show.
    pub fn stop_effect(&mut self) -> Result<()> {
        let id = self.ids.next();
        let frame = protocol::stop_effect_frame(id);
        self.send_raw(&frame)?;
        Ok(())
    }

    /// Send one per-LED screen sync frame (SC, command 0x80).
    ///
    /// `colors.len()` must be at most the strip's LED count. When `merge` is
    /// true, equal neighbouring colours collapse into range records.
    /// Returns bytes written on the wire.
    pub fn send_colors(&mut self, colors: &[[u8; 3]], merge: bool, led_count: u16) -> Result<usize> {
        let count = colors.len();
        if count == 0 || count > MAX_LEDS {
            bail!("invalid LED count {count} for a sync frame");
        }
        if count > led_count as usize {
            // Rule learned on real hardware: addressing LEDs above the strip
            // count can hang the controller. Never let that frame go out.
            bail!("refusing to send {count} LEDs to a {led_count}-LED strip");
        }
        let id = self.ids.next();
        let mut frame = std::mem::take(&mut self.frame);
        if merge {
            protocol::sc_frame_merged_into(&mut frame, id, colors);
        } else {
            protocol::sc_frame_per_led_into(&mut frame, id, colors);
        }
        let bytes = frame.len();
        let result = self.send_raw(&frame);
        self.frame = frame;
        result?;
        Ok(bytes)
    }

    /// Send a solid colour to the whole strip using one SC range record.
    pub fn send_solid(&mut self, color: [u8; 3], led_count: u16) -> Result<usize> {
        let id = self.ids.next();
        let last = led_count.min(MAX_LEDS as u16) as u8;
        let mut frame = std::mem::take(&mut self.frame);
        protocol::sc_frame_into(&mut frame, id, &[(1, last, color)]);
        let bytes = frame.len();
        let result = self.send_raw(&frame);
        self.frame = frame;
        result?;
        Ok(bytes)
    }
}
