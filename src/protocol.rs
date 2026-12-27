//! Robobloq SyncLight USB HID protocol (VID 0x1A86, PID 0xFE07).
//!
//! Reconstructed from public reverse-engineering notes and driver code
//! (HyperHDR `DriverHidSyncLight.cpp`, OpenDX `DX-Light-protocol.md`,
//! ambibox-led-ambilight `docs/PROTOCOL.md`, OpenRGB Robobloq driver) and
//! validated against real hardware by `probe`.
//!
//! Transport: 64-byte HID output reports, report id 0. Through hidapi a write
//! is 65 bytes: `[0x00, chunk 0 .. chunk 63]`. A frame longer than 64 bytes is
//! split into consecutive reports; continuation reports carry raw frame bytes
//! with no header, and the last report is zero padded.
//!
//! Two frame kinds, both big endian, both ending in an 8-bit additive checksum
//! (`sum(all previous bytes) & 0xFF`):
//!
//! * `RB` short command: `'R' 'B' len id action payload... checksum`
//!   `len` is the whole frame including the checksum.
//! * `SC` screen sync:  `'S' 'C' len_hi len_lo id 0x80 records... checksum`
//!   `len` (u16) is the whole frame including the checksum.
//!   Each record is 5 bytes: `[first_led, R, G, B, last_led]`, LEDs are 1-based
//!   and `last_led` is inclusive. One record per LED is `[i, R, G, B, i]`.
//!   A solid colour is `[1, R, G, B, count]`.
//!
//! Hard-won hardware rules (see docs/hardware-validation.md):
//! * never address an LED above the strip's LED count: the controller can hang;
//! * never send command 0x91 to the HID model: it stalls the port.

/// USB vendor id (WCH / QinHeng).
pub const VENDOR_ID: u16 = 0x1A86;
/// USB product id of the HID controller ("ROBOBLOQ" / "USBHID").
pub const PRODUCT_ID: u16 = 0xFE07;

/// HID usage page of the lighting interface (interface 0).
pub const USAGE_PAGE: u16 = 0xFF00;
/// HID usage of the lighting interface.
pub const USAGE: u16 = 0x0001;

/// Payload size of one HID report. Writes are `REPORT_SIZE + 1` bytes because
/// report id 0 is prepended.
pub const REPORT_SIZE: usize = 64;

/// Largest LED count the protocol can address (LED 254 is reserved as "to end"
/// in range payloads).
pub const MAX_LEDS: usize = 253;

// Action codes.
pub const CMD_SYNC_SCREEN: u8 = 0x80;
pub const CMD_READ_DEVICE_INFO: u8 = 0x82;
pub const CMD_READ_DEVICE_UUID: u8 = 0x83;
pub const CMD_SET_LED_EFFECT: u8 = 0x85;
pub const CMD_SET_SECTION_LED: u8 = 0x86;
pub const CMD_SET_BRIGHTNESS: u8 = 0x87;
pub const CMD_TURN_OFF_LIGHT: u8 = 0x97;

/// Lowest brightness value the vendor app sends with command 0x87.
pub const MIN_BRIGHTNESS: u8 = 5;

/// 8-bit additive checksum used by every frame.
#[inline]
pub fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
}

/// Rolling message id, 1..=254, as the vendor app sends it.
#[derive(Debug, Clone)]
pub struct MessageIds {
    last: u8,
}

impl Default for MessageIds {
    fn default() -> Self {
        Self { last: 0 }
    }
}

impl MessageIds {
    pub fn next(&mut self) -> u8 {
        // 0 -> 1, 254 -> 1 (never emits 0 or 255)
        self.last = self.last % 254 + 1;
        self.last
    }
}

/// Build an `RB` frame: `'R' 'B' len id action payload... checksum`.
pub fn rb_frame(id: u8, action: u8, payload: &[u8]) -> Vec<u8> {
    let total = 6 + payload.len();
    assert!(total <= REPORT_SIZE, "RB frame of {total} bytes does not fit one report");
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(b"RB");
    frame.push(total as u8);
    frame.push(id);
    frame.push(action);
    frame.extend_from_slice(payload);
    let chk = checksum(&frame);
    frame.push(chk);
    frame
}

/// Append one `SC` sync frame to `out`.
///
/// `ranges` are `(first, last, [r, g, b])`, 1-based and inclusive. The caller
/// must keep every LED index within the strip's LED count.
pub fn sc_frame_into(out: &mut Vec<u8>, id: u8, ranges: &[(u8, u8, [u8; 3])]) {
    let total = 7 + 5 * ranges.len();
    assert!(total <= u16::MAX as usize, "SC frame too long");
    out.clear();
    out.reserve(total);
    out.extend_from_slice(b"SC");
    out.extend_from_slice(&(total as u16).to_be_bytes());
    out.push(id);
    out.push(CMD_SYNC_SCREEN);
    for &(first, last, [r, g, b]) in ranges {
        out.extend_from_slice(&[first, r, g, b, last]);
    }
    let chk = checksum(out);
    out.push(chk);
}

/// Append one `SC` sync frame with one record per LED: `[i, R, G, B, i]`.
///
/// `colors.len()` must not exceed [`MAX_LEDS`].
pub fn sc_frame_per_led_into(out: &mut Vec<u8>, id: u8, colors: &[[u8; 3]]) {
    assert!(!colors.is_empty() && colors.len() <= MAX_LEDS, "invalid LED count {}", colors.len());
    let total = 7 + 5 * colors.len();
    out.clear();
    out.reserve(total);
    out.extend_from_slice(b"SC");
    out.extend_from_slice(&(total as u16).to_be_bytes());
    out.push(id);
    out.push(CMD_SYNC_SCREEN);
    for (i, &[r, g, b]) in colors.iter().enumerate() {
        let n = (i + 1) as u8;
        out.extend_from_slice(&[n, r, g, b, n]);
    }
    let chk = checksum(out);
    out.push(chk);
}

/// Append one `SC` sync frame with one record per LED, returned as a new Vec.
pub fn sc_frame_per_led(id: u8, colors: &[[u8; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + 5 * colors.len());
    sc_frame_per_led_into(&mut out, id, colors);
    out
}

/// Append one `SC` sync frame, collapsing runs of identical neighbouring
/// colours into one `[first, R, G, B, last]` record.
///
/// The controller accepts range records (HyperHDR uses them by default and
/// OpenDX confirmed range merging on a real controller), so a dark or uniform
/// screen becomes a frame of a few bytes instead of `5 * led_count`.
pub fn sc_frame_merged_into(out: &mut Vec<u8>, id: u8, colors: &[[u8; 3]]) {
    assert!(!colors.is_empty() && colors.len() <= MAX_LEDS, "invalid LED count {}", colors.len());
    let mut ranges: Vec<(u8, u8, [u8; 3])> = Vec::with_capacity(colors.len());
    for (i, &c) in colors.iter().enumerate() {
        let n = (i + 1) as u8;
        match ranges.last_mut() {
            Some(last) if last.2 == c => last.1 = n,
            _ => ranges.push((n, n, c)),
        }
    }
    sc_frame_into(out, id, &ranges);
}

/// Merged variant that returns a new Vec.
pub fn sc_frame_merged(id: u8, colors: &[[u8; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + 5 * colors.len());
    sc_frame_merged_into(&mut out, id, colors);
    out
}

/// Split a frame into zero-padded 64-byte HID output reports, each prefixed
/// with report id 0 (so 65 bytes per report, ready for `hidapi::HidDevice::write`).
pub fn reports(frame: &[u8]) -> Vec<[u8; REPORT_SIZE + 1]> {
    frame
        .chunks(REPORT_SIZE)
        .map(|chunk| {
            let mut report = [0u8; REPORT_SIZE + 1];
            report[1..1 + chunk.len()].copy_from_slice(chunk);
            report
        })
        .collect()
}

/// Number of HID reports a frame of `len` bytes takes.
#[inline]
pub fn report_count(len: usize) -> usize {
    len.div_ceil(REPORT_SIZE)
}

/// Decoded `readDeviceInfo` (0x82) reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Device/model id bytes 5..7 as a u16 big endian (e.g. 0x0006 on FE0C).
    pub model: u16,
    /// Unknown byte 7 of the id (kept for diagnostics).
    pub model_byte: u8,
    /// Screen size in inches.
    pub size_inch: u8,
    /// Number of addressable LEDs in the strip.
    pub led_count: u16,
    /// 8-byte controller UUID (WCH chip unique id).
    pub uuid: [u8; 8],
    /// Current controller brightness register.
    pub brightness: u8,
    /// Firmware version (major, minor, patch).
    pub firmware: (u8, u8, u8),
}

/// Parse a `readDeviceInfo` (0x82) reply.
///
/// Layout (OpenDX, verified on a real controller; same on HID 1A86:FE07):
/// `0..2 "RB"`, `2 len`, `3 id`, `4 0x82`, `5..7 model u16be`, `7 model byte`,
/// `8 size (inch)`, `9 0x01`, `10..12 led count u16be`, `12..20 uuid`,
/// `20 brightness`, `21..24 firmware major.minor.patch`.
///
/// `expected_id` is the message id of the request. Pass `None` to accept any.
/// `reply` may be a full 64-byte report with trailing zero padding.
pub fn parse_device_info(reply: &[u8], expected_id: Option<u8>) -> Option<DeviceInfo> {
    if reply.len() < 24 || &reply[0..2] != b"RB" || reply[4] != CMD_READ_DEVICE_INFO {
        return None;
    }
    if let Some(id) = expected_id {
        if reply[3] != id {
            return None;
        }
    }
    let mut uuid = [0u8; 8];
    uuid.copy_from_slice(&reply[12..20]);
    let led_count_be = u16::from_be_bytes([reply[10], reply[11]]);
    // Readers that take only byte 11 work up to 255; byte 10 is the high byte.
    Some(DeviceInfo {
        model: u16::from_be_bytes([reply[5], reply[6]]),
        model_byte: reply[7],
        size_inch: reply[8],
        led_count: led_count_be,
        uuid,
        brightness: reply[20],
        firmware: (reply[21], reply[22], reply[23]),
    })
}

/// `readDeviceInfo` request frame.
pub fn read_device_info_frame(id: u8) -> Vec<u8> {
    rb_frame(id, CMD_READ_DEVICE_INFO, &[])
}

/// `setBrightness` request frame.
pub fn set_brightness_frame(id: u8, value: u8) -> Vec<u8> {
    rb_frame(id, CMD_SET_BRIGHTNESS, &[value.max(MIN_BRIGHTNESS)])
}

/// `setSectionLED` request for one solid colour over the whole strip:
/// payload `[1, R, G, B, last]` (or `254` = to the end).
pub fn solid_color_frame(id: u8, color: [u8; 3], last_led: u8) -> Vec<u8> {
    rb_frame(id, CMD_SET_SECTION_LED, &[1, color[0], color[1], color[2], last_led])
}

/// `turnOffLight` / stop-effect request frame (no payload).
pub fn stop_effect_frame(id: u8) -> Vec<u8> {
    rb_frame(id, CMD_TURN_OFF_LIGHT, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_is_wrapping_sum() {
        assert_eq!(checksum(&[0x52, 0x42, 0x07, 0x01, 0x87, 0xc8]), 0xeb);
        assert_eq!(checksum(&[0xff, 0x02]), 0x01);
    }

    #[test]
    fn brightness_frame_matches_capture() {
        // Captured from the vendor app: brightness 200, id 1.
        let frame = set_brightness_frame(1, 200);
        assert_eq!(frame, [0x52, 0x42, 0x07, 0x01, 0x87, 0xc8, 0xeb]);
    }

    #[test]
    fn brightness_clamps_to_firmware_minimum() {
        assert_eq!(set_brightness_frame(1, 0), [0x52, 0x42, 0x07, 0x01, 0x87, 0x05, 0x28]);
    }

    #[test]
    fn read_info_frame() {
        // id 2, as the vendor app starts.
        let frame = read_device_info_frame(2);
        assert_eq!(frame, [0x52, 0x42, 0x06, 0x02, 0x82, 0x1e]);
    }

    #[test]
    fn solid_section_frame_matches_vendor_capture() {
        // LEDs 1..65 blue, captured from the vendor app, id 0x0e:
        // 52 42 10 0e 86 | 01 00 00 ff 41 | ... (second range trailing zeros)
        let frame = rb_frame(0x0e, CMD_SET_SECTION_LED, &[0x01, 0x00, 0x00, 0xff, 0x41, 0x42, 0x00, 0x00, 0x00, 0xfe]);
        assert_eq!(&frame[..11], [0x52, 0x42, 0x10, 0x0e, 0x86, 0x01, 0x00, 0x00, 0xff, 0x41, 0x42]);
        assert_eq!(frame.len(), 0x10);
        assert_eq!(*frame.last().unwrap(), 0xb9);
    }

    #[test]
    fn per_led_frame_layout() {
        let colors = [[255, 0, 0], [0, 255, 0], [0, 0, 255]];
        let frame = sc_frame_per_led(7, &colors);
        assert_eq!(frame.len(), 7 + 5 * 3);
        assert_eq!(&frame[0..2], b"SC");
        assert_eq!(u16::from_be_bytes([frame[2], frame[3]]) as usize, frame.len());
        assert_eq!(frame[4], 7);
        assert_eq!(frame[5], 0x80);
        assert_eq!(&frame[6..21], &[1, 255, 0, 0, 1, 2, 0, 255, 0, 2, 3, 0, 0, 255, 3]);
        assert_eq!(*frame.last().unwrap(), checksum(&frame[..frame.len() - 1]));
    }

    #[test]
    fn frame_length_71_leds_is_362_bytes() {
        let colors = vec![[10u8, 20, 30]; 71];
        let frame = sc_frame_per_led(1, &colors);
        assert_eq!(frame.len(), 362);
        assert_eq!(report_count(frame.len()), 6);
    }

    #[test]
    fn merged_frame_collapses_runs() {
        let mut colors = vec![[0u8, 0, 0]; 10];
        colors[3] = [255, 255, 255];
        colors[4] = [255, 255, 255];
        let frame = sc_frame_merged(1, &colors);
        // ranges: 1..3 black, 4..5 white, 6..10 black = 3 records
        assert_eq!(frame.len(), 7 + 5 * 3);
        assert_eq!(&frame[6..11], &[1, 0, 0, 0, 3]);
        assert_eq!(&frame[11..16], &[4, 255, 255, 255, 5]);
        assert_eq!(&frame[16..21], &[6, 0, 0, 0, 10]);
    }

    #[test]
    fn reports_are_zero_padded_65_byte_writes() {
        let colors = vec![[1u8, 2, 3]; 20]; // 107 bytes -> 2 reports
        let frame = sc_frame_per_led(1, &colors);
        assert_eq!(frame.len(), 107);
        let reps = reports(&frame);
        assert_eq!(reps.len(), 2);
        assert_eq!(reps[0][0], 0);
        assert_eq!(&reps[0][1..], &frame[..64]);
        assert_eq!(&reps[1][1..44], &frame[64..]);
        assert!(reps[1][44..].iter().all(|&b| b == 0));
    }

    #[test]
    fn message_ids_roll_1_to_254() {
        let mut ids = MessageIds::default();
        assert_eq!(ids.next(), 1);
        assert_eq!(ids.next(), 2);
        for _ in 0..252 {
            ids.next();
        }
        assert_eq!(ids.next(), 1);
    }

    #[test]
    fn parse_device_info_reads_fields() {
        // Real reply captured on a 1A86:FE0C controller, fw 1.1.2, 27", 63 LEDs.
        let reply = [
            0x52, 0x42, 0x0d, 0x02, 0x82, 0x00, 0x06, 0x03, 0x1b, 0x01, 0x00, 0x3f, 0xcd, 0xab, 0xd5, 0x0a,
            0x65, 0xbc, 0x07, 0x73, 0xf5, 0x01, 0x01, 0x02, 0x00,
        ];
        let info = parse_device_info(&reply, Some(2)).unwrap();
        assert_eq!(info.size_inch, 27);
        assert_eq!(info.led_count, 63);
        assert_eq!(info.firmware, (1, 1, 2));
        assert_eq!(info.brightness, 0xf5);
        assert_eq!(info.uuid, [0xcd, 0xab, 0xd5, 0x0a, 0x65, 0xbc, 0x07, 0x73]);
        assert!(parse_device_info(&reply, Some(3)).is_none());
    }

    #[test]
    fn parse_device_info_handles_zero_padding() {
        let mut reply = [0u8; 64];
        let body = [0x52, 0x42, 0x19, 0x05, 0x82, 0x00, 0x05, 0x01, 0x22, 0x01, 0x00, 0x4e, 1, 2, 3, 4, 5, 6, 7, 8, 0xc8, 1, 9, 4];
        reply[..body.len()].copy_from_slice(&body);
        let info = parse_device_info(&reply, Some(5)).unwrap();
        assert_eq!(info.led_count, 78);
        assert_eq!(info.size_inch, 34);
        assert_eq!(info.firmware, (1, 9, 4));
        assert_eq!(info.brightness, 0xc8);
    }
}
