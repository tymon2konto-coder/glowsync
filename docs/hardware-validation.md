# Hardware validation record

Measured on the development PC with `probe` (see `src/bin/probe.rs`).

## Device under test

| Item | Value |
|---|---|
| USB path | `USB\VID_1A86&PID_FE07` (WCH controller) |
| Maker / product / serial strings | `ROBOBLOQ` / `USBHID` / `0123456789` |
| Lighting interface | interface 0, usage page `0xFF00`, usage `0x0001`, 64-byte reports |
| Other interface | interface 1 is a keyboard (shows an error in Device Manager on this PC; not used) |
| Strip | Robobloq SyncLight USB strip, **66 LEDs** |
| Firmware | **1.7.4** |
| Controller brightness register at first contact | `0x28` (40) |
| UUID | `cd ab dc 7e 1b bc c4 e6` |

## `probe info --raw`

Request `0x82` (id 200) got this 64-byte input report (zero padding removed):

```
52 42 19 c8 82 | 00 00 00 00 | 01 | 00 42 | cd ab dc 7e 1b bc c4 e6 | 28 | 01 07 04
RB len id  act    model/size   01   LEDs     UUID                    bright  fw
```

Findings:
- LED count at bytes 10..11 (u16 big endian) = `0x0042` = 66.
- Firmware at bytes 21..23 = 1.7.4.
- Brightness at byte 20 = 0x28.
- Reply length byte 2 = 0x19 = 25, same as the HID example in OpenDX.
- Bytes 5..8 (model id and screen size) are **zero** on this controller. The
  size in inches cannot be read from this firmware, so GlowSync does not use
  it. The LED count is read from the device and used as the hard upper limit
  for every frame.

## Frame timing (`probe bench`)

66 LEDs per-LED frame = `7 + 5*66` = 337 bytes = **6 HID reports**.

| Frame kind | Bytes | Reports | ms per frame | fps |
|---|---|---|---|---|
| per-LED records | 337 | 6 | 6.00 | 166.7 |
| merged ranges (smooth picture) | 322 | 6 | 5.04 | 198.3 |
| solid colour (one range) | 12 | 1 | ~1 | -- |

The controller paces writes at one 64-byte report per 1 ms USB frame. Write
time is therefore **`reports x 1 ms`**, and the number of reports is the
latency that matters:

- 66 LEDs per-LED frame: 6 reports = 6 ms serialisation.
- A uniform or dark screen after range merging: 1 report = 1 ms.
- Merging only saves a report when the frame drops to 320 bytes or fewer
  (62 ranges or fewer). Otherwise the frame is still 6 reports.

`probe pacing` confirms the per-report cost:

| Inter-report delay | ms per frame | fps |
|---|---|---|
| 0 us (back-to-back) | 6.00 | 166.7 |
| 250 us | 6.33 | 157.9 |
| 500 us | 7.93 | 126.1 |
| 1000 us | 11.33 | 88.2 |
| 2000 us | 16.07 | 62.2 |

Decision: **inter-report delay defaults to 0** (reports back-to-back). The USB
endpoint already spaces reports 1 ms apart, so an extra sleep only adds
latency. The value stays configurable (`device.inter_report_delay_us`).

Sources conflict on this point: HyperHDR and OpenDX insert a 1 ms pause
between continuation reports; ambibox-led-ambilight reports that a pause makes
the controller drop the frame. With back-to-back writes each report still
costs 1 ms on the wire, which matches what both groups measured. Back-to-back
was stable for 90 consecutive frames plus the pattern tests on this strip.

## Pattern tests

| Command | Frame | Result |
|---|---|---|
| `probe gradient` | per-LED records, 66 unique colours, 6 reports | writes OK, strip stayed alive |
| `probe ranges` | merged ranges, 3 records (1-5 red, 6-10 green, 11-66 blue) | writes OK, strip stayed alive |
| `probe solid` / `probe off` | one range record | writes OK |

After every pattern the controller still answered `readDeviceInfo`.

**Not checked by software:** whether the range record displays exactly as
intended on the LEDs. SC frames get no acknowledgement from the controller, so
only a person looking at the strip can confirm the colours. `probe ranges`
shows the test pattern; check that LEDs 1-5 are red, 6-10 green and the rest
blue. GlowSync has a `device.merge_ranges` setting (default on); set it to
`false` to always send one record per LED.

## Rules encoded in the driver

1. Open only the lighting interface (usage page `0xFF00`, usage 1).
2. Never send a frame with more LEDs than the LED count read from the device.
3. Do not send command `0x91` (stalls the port on this hardware family).
4. Send the reports of one frame back-to-back (delay 0 by default).
5. After a write error or unplug, close the handle and reopen it; never keep
   writing to a dead handle.
6. On exit, send a black frame so the strip does not stay on the last colour.

## Brightness handling

The device brightness register is left at **255** by GlowSync. Brightness,
white balance and gamma are all applied in software so the calibration stays
exact at every brightness level. The first run raises the register from 40 to
255 once, and the value is not stored in the config.
