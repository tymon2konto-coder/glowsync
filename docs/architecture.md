# GlowSync architecture and design decisions

## 1. Goal and constraints

GlowSync is a drop-in replacement for Robobloq SyncLight on Windows. It must
drive the existing USB controller directly, make white and colours accurate,
keep end-to-end delay small, and stay light on CPU and memory.

Facts that drove the design:

* The controller is a USB HID device (`1A86:FE07`, vendor usage page `0xFF00`).
  It accepts 64-byte output reports: one report costs about **1 ms** on the
  wire, so the frame size in reports is the latency unit.
* Screen sync frames (`SC`, command `0x80`) carry 5-byte records
  `[first, R, G, B, last]`; one record per LED gives `7 + 5 * LED` bytes.
  A 66-LED frame is 337 bytes = 6 reports = 6 ms.
* The strip has its own LED white point and gamma; the monitor is sRGB. Correct
  colour needs linear-light processing and a per-strip calibration.
* The strip gives no feedback for colour frames: there is no acknowledgement
  and no measured LED colour. Calibration is therefore feed-forward: white
  balance by eye or measured xy values entered by the user.

## 2. Module boundaries

| Module | Responsibility | Depends on | Tested by |
|---|---|---|---|
| `protocol` | Frame encoding/decoding only, no I/O | nothing | unit tests with captured frames |
| `device::hid` | HID open/select, report writes, info query | `protocol`, hidapi | `probe`, live app |
| `color` | sRGB transfer, Mat3, CIE xy, hue-preserving clamp | nothing | unit tests with known values |
| `calibration` | WB gains, CCM, measurements -> matrix, gamma | `color` | unit tests (identity, cool white, real gamut) |
| `sampling` | Layout -> placements -> pixel zone rectangles | nothing | unit tests for every start corner/direction |
| `pipeline` | Zone sampling -> linear light -> calibration -> smoothing -> 8-bit | the above | unit tests per stage |
| `config` | TOML model, clamping, validation | serde/toml | round-trip tests |
| `capture` (Win) | DXGI duplication, GPU downscale, HDR decode, readback | windows | live run, monitor test |
| `engine` (Win) | Threads, mailbox, device reconnect, stats | all above | headless runs |
| `ui` (Win) | egui settings window, calibration wizard, tray | eframe, tray-icon, muda | launched and inspected |

The pure modules hold all colour and protocol logic, so behaviour can be
checked without hardware. Nothing in `pipeline` or `sampling` allocates per
frame (buffers are reused).

## 3. Threading model

Three threads, no shared lock on the hot path:

```
capture thread                          sender thread
  acquire frame (DXGI, 16 ms wait)        take newest frame (one-slot mailbox)
  GPU downscale -> linear RGBA16F         encode SC/RB frame
  read back small texture                 write 65-byte HID reports
  zone sample + colour pipeline           update stats
  publish newest colours  ─────────────►  (old unsent frame is replaced)
```

* **One-slot mailbox** (`LatestSlot`): a new frame overwrites an unsent one.
  The strip always gets the newest picture. There is no queue that could build
  delay. Replaced frames are counted in `frames_dropped` (0 in normal runs).
* **Capture thread** owns the capturer and `FrameProcessor`. It also handles the
  non-capture modes (static colour, off, test pattern) at about 60 Hz so
  transitions are smooth and slider changes apply at once.
* **Sender thread** owns the HID handle. It applies device settings
  (brightness register, inter-report delay), writes frames and handles errors:
  on a write error or unplug it closes the handle, clears the LED count and
  retries opening once per second. On shutdown it writes a black frame before
  closing. This avoids "stuck last colour" and writing into a dead handle.
* **UI thread** only reads atomics and swaps an `Arc<Runtime>` config snapshot
  (`arc-swap`). A config change bumps `generation`; capture rebuilds the zone
  map only when layout, LED count or frame size changed, so smoothing history
  survives colour slider changes.
* The LED count comes from the device (`readDeviceInfo`). Until it is known the
  capture thread idles. Every frame is checked against it (`send_colors`
  refuses more LEDs than the strip has), because addressing LEDs above the
  strip count can hang the controller.

## 4. Capture pipeline (Windows)

* **DXGI Desktop Duplication** on the chosen monitor, `AcquireNextFrame(16)`.
  `DXGI_ERROR_WAIT_TIMEOUT` means no new desktop frame (the screen is static)
  and just loops. `DXGI_ERROR_ACCESS_LOST` (mode change, lock screen, GPU reset)
  recreates the capturer after 150 ms.
* **GPU downscale**: the desktop texture is drawn with a fullscreen triangle
  into a small `R16G16B16A16_FLOAT` target (width `capture.small_width`,
  default 320, so 320x180 for 16:9). Each output pixel is a **box average** of
  its full source footprint: 16 bilinear taps (4 x 4) spread across the
  footprint (`ddx` + `ddy` of uv), each linearised before averaging, so the
  small frame is a true downscale and not a point sample. The pixel shader
  outputs **linear sRGB float**, so the CPU never decodes gamma and never
  touches a full-resolution frame (about 460 KB read back per frame instead of
  8 MB).
* **Shader variants** by input format and DXGI colour space:
  * `B8G8R8A8` / 10-bit in SDR: sRGB EOTF to linear.
  * `R16G16B16A16_FLOAT` (scRGB, HDR desktop): linear already; divided by the
    desktop SDR white level in scRGB units (`SDR white nits / 80`).
  * `R10G10B10A2` with the HDR10 colour space: ST.2084 EOTF, Rec.2020 ->
    Rec.709 matrix, divided by the SDR white level in nits.
  * The SDR white level comes from `DisplayConfigGetDeviceInfo`
    (`GET_SDR_WHITE_LEVEL`, in units of 1/1000 of 80 nits); 200 nits fallback.
  * The test PC is SDR, so only the SDR path was exercised live. The HDR paths
    follow the DXGI/ST.2084 definitions and are marked untested in README.
* **Frame rate limit** `capture.fps` (default 60): after an acquire the next one
  is not due before `1/fps`, so the desktop's 164 Hz refresh does not turn into
  164 colour updates per second.
* `D3D11CreateDevice` is created with the default hardware adapter (passing an
  adapter from `EnumAdapters1` returned `E_INVALIDARG` on the test PC with
  windows-rs 0.101). The requested monitor is then an attached output of that
  device's own adapter. On multi-GPU systems only outputs of the default GPU
  are capturable; this is a documented limitation.

## 5. Colour pipeline (linear light after sampling)

Order per LED zone, after sampling the zone's pixels (see below):

**Zone sampling** is a trimmed, perceptual mean. Every pixel is encoded to
output drive (`linear ^ (1 / gamma)`); the brightest `color.detail_reject`
fraction of the zone (default 0.10, ranked by linear luminance) is dropped;
the rest are averaged in drive space and the mean is converted back to linear
(`mean ^ gamma`). A uniform zone keeps its exact colour; a tiny zone (1x1)
is never emptied. A small bright object (cursor, icon, subtitle) therefore
cannot pull its LED bright, and bright pixels no longer outweigh dark ones the
way they did in a linear-light mean.

After the per-zone means, each LED is blended with its two neighbours in
drive space: `own * (1 - led_blend) + (prev + next) * led_blend / 2`
(default 0.25; the two strip ends clamp to themselves), then converted back
to linear. A uniform zone keeps its colour; a sharp colour edge along the
strip softens.

1. **Hue-preserving clamp** to 0..1 (HDR or overshoot values are scaled by
   max-component, so hue does not change).
2. **Black level cut**: `c = max(0, (c - b) / (1 - b))`.
3. **Saturation** around luminance: `c = Y + (c - Y) * s`, `Y = 0.2126R +
   0.7152G + 0.0722B`; then hue-preserving clamp.
4. **Calibration matrix** `M = CCM * diag(wb)` -> linear LED light, clamp.
5. **Brightness** multiply (linear).
6. **LED gamma**: `drive = light^(1 / gamma)` (default 2.2).
7. **Temporal smoothing** (on the output drive): separate attack and release
   time constants (`alpha = 1 - exp(-dt / tau)`, frame-rate independent),
   per-LED snap when the largest channel jump exceeds `snap_delta` times the
   current full-white output drive (scene cuts; `snap_delta` 1.0 = never
   snap), instant on the first frame after start/pause/layout change. The
   capture thread also runs this step when no new desktop image arrives, so a
   fade keeps moving at up to `capture.fps` between desktop frames.
8. **Quantise** to 8-bit with optional per-LED/channel error diffusion (the
   running error is added before rounding; long-run average is exact, which
   removes banding on dark gradients).
9. **Deadband**: if no LED's un-dithered value differs from the last sent
   frame by more than `deadband` 8-bit steps, the frame is not sent at all.

Decisions:

* **Linear light everywhere** – averaging, saturation, brightness and matrix
  mixing are only physically meaningful in linear light, so this is done before
  gamma encoding. sRGB transfer is used only to decode captured pixels (in the
  shader) and for UI colour values.
* **Brightness in software, register at 255** – the controller register scales
  output non-linearly or not at all depending on firmware; keeping it at 255
  and scaling linear light makes calibration valid at every brightness.
* **Calibration stays feed-forward** – `CCM` default is identity and `wb`
  default is 1. The user calibrates by eye with test patches, or enters
  measured xy of the LED primaries/white; `ccm_from_measurements` then computes
  `inv(M_led) * M_srgb(target white)`. White may map above 1 when the LED
  gamut cannot reach the target white; the pipeline scales that colour down
  without hue shift rather than clipping channels (which would tint).
* **Trimmed perceptual zone mean** – linear-light averaging gave one white
  pixel 100x the weight of a dark grey one, and weighted bright pixels far
  more than the eye does, so a small coloured object took over its LED.
  Encoding pixels to drive before averaging matches the eye; dropping the
  brightest slice first removes small details entirely.
* **Near-black toe** – brightness (0.15) applied before the LED gamma (1/2.2)
  lifts video black (sRGB ~16) to about 10 of 255 LED codes, which reads as a
  faint green glow once the room is dark. After gamma, a zone whose brightest
  source channel is below `color.black_toe` (default 0.009 linear) is scaled
  by a quartic toe: 1 at the threshold, 0 at a third of it. Zones above the
  threshold (dark scenes) are unchanged; a screen of true 0 gives output 0.
* **Smoothing after gamma, in output drive** – the eye sees LED drive roughly
  linearly, so easing the drive value gives even fades. Smoothing linear light
  and then applying gamma makes the first frame out of black jump (at gamma
  2.2 a 15% linear step is a 42% output step) and the rest creep.
* **Deadband on the un-dithered value** – the skip test compares the rounded
  un-dithered 8-bit codes, so ±1 LSB dither chatter never resends a frame on a
  static scene, while `deadband = 0` still sends every real 1-step fade.
* **Smoothing ticks without a new desktop frame** – when Desktop Duplication
  reports no new frame, the pipeline re-runs on the last sampled colours at up
  to `capture.fps`, so fades do not freeze and step at the video frame rate.
* **Rejected**: 3D `.cube` LUT import (matrix + 1D gamma covers the requested
  controls; would be a separate feature); per-zone calibration (measured LED
  variation is not available without a camera per zone).

## 6. LED layout and zone sampling

`LayoutConfig` describes the strip as seen from the FRONT of the screen:
counts for left/top/right/bottom (bottom usually 0), the start corner (where
LED 1 sits), and direction (clockwise/counter-clockwise). Walking clockwise
from bottom-left: left side bottom->top, top left->right, right top->bottom,
bottom right->left. Each of the N LEDs owns a 1/N slice of that perimeter;
its zone is the slice projected inward from that screen edge by `depth`
(fraction of the shorter screen side) starting `inset` inside the edge. Zones
are converted once to integer pixel rectangles in the small captured frame;
at 320x180 each zone is a few pixels wide, enough for a stable average.

The device reports the LED count but not the mounting, so the default split
for 66 LEDs is 16/34/16 (balanced 3 sides) and the user confirms the physical
order with the test pattern (left red, top green, right blue, bottom yellow,
last LED white; sent raw, without calibration). Frame count mismatch between
layout and device disables screen output with a clear message instead of
sending unsafe frames.

## 7. USB transport and pacing

* Reports: a frame is split into 64-byte chunks, each written as 65 bytes
  (report id 0 + 64). Default inter-report delay 0 (back-to-back); each report
  already takes ~1 ms on the endpoint (measured: 6.0 ms for 6 reports, 11.3 ms
  with an extra 1 ms sleep). The delay stays configurable.
* Measured on the reference strip: per-LED 66-LED frame 6.00 ms (166.7 fps
  max), smooth merged frame 5.04 ms, single-range frame ~1 ms. At 60 fps the
  6-report frame uses 36% of USB time; at 48 fps about 28%.
* Range records: equal neighbours collapse into `[first, R, G, B, last]`.
  Solid colour and black use one record (1 report, 1 ms). Merging only saves a
  report when the total drops to <= 320 bytes (<= 62 ranges); for detailed
  images it is mostly neutral and never worse than per-LED.
* `0x82 readDeviceInfo` is read with a 600 ms deadline, matching the reply's
  message id so stale queued replies are skipped. `0x97` (stop effect) and
  `0x87` (brightness) are sent once when the device opens. Command `0x91` is
  never sent (stalls the port on this hardware family). Sequence ids run
  1..=254.

## 8. Latency budget (measured on the test PC, 1920x1080 @ 164 Hz, SDR)

| Stage | Per-LED 66 LEDs | Merged / solid |
|---|---|---|
| Desktop present -> acquired | not reported by this driver (stat stays 0.00 ms) | same |
| GPU downscale + readback (inside acquire) | included in capture loop, not separately exposed | |
| Zone sample + colour pipeline | 0.12 ms | 0.01 ms |
| Mailbox handoff + wake | < 0.2 ms | < 0.2 ms |
| USB encode + write (6 reports vs 1 report) | 5.7 ms | ~1.0 ms |
| **Frame ready -> USB write done** | **~5.9 ms** | **~1.0-1.7 ms** |

Add the monitor scan-out and LED PWM/driver delay, which software cannot
measure. Capture runs at ~49 fps on a mostly static desktop (new frames only
when the desktop changes) and is capped at 60 fps by config.

## 9. Configuration

TOML file `glowsync.toml` next to the exe (`--config`/`GLOWSYNC_CONFIG`
override). Unknown keys are an error (a typo must not silently do nothing);
missing keys take defaults. Everything is clamped in `Config::sanitize`
(e.g. fps 1..240, brightness 0..1, gamma 0.5..4, deadband 0..8). The UI applies
changes live and writes the file 600 ms after the last change; "Reload from
file" reads it back. The file contains no machine-specific secrets.

## 10. UI

egui/eframe (glow backend) settings window with five tabs:

* **Colour & motion** – brightness, saturation, black level, gamma, attack,
  release, snap, deadband, dither, monitor, fps, frame width, HDR mode.
* **LED layout** – side counts, total vs strip LED count (green/red), balanced
  split buttons, start corner, direction, depth, inset, test pattern.
* **Calibration** – white/grey/red/green/blue test patches with an on-screen
  swatch, WB gains, editable 3x3 matrix, measured-primaries calculator, reset
  buttons. Patches switch the strip to calibrated static colour so slider
  changes are visible immediately.
* **Device** – connection state, LED count, firmware, brightness register,
  config path, USB options, save/reload/reset.
* **Stats** – capture and USB fps, pipeline time, USB write time, end-to-end
  latency, frame counts sent/skipped/dropped.

A tray icon (tray-icon + muda) gives Show, Screen sync, Turn LEDs off and
Quit. Closing the window or quitting turns the strip off (black frame) and
joins the worker threads.

## 11. Known limitations

* Windows only (DXGI capture and the UI use Windows APIs). `protocol`,
  `color`, `calibration`, `sampling`, `pipeline` and `config` are portable.
* One strip per process; the controller serial number is identical on every
  unit so multiple strips cannot be told apart reliably.
* The strip's per-LED variation is not corrected; calibration is global.
* No HDR display was available to validate the scRGB/HDR10 shader paths live.
* The "desktop image age" statistic stays 0.00 ms when the driver leaves
  `LastPresentTime` at 0 (as seen on the test PC).
* 3D LUT (`.cube`) import and audio-reactive modes are not implemented; this
  replacement targets accurate screen sync.
