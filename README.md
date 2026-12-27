# GlowSync

Colour-calibrated, low-latency ambient lighting for **Robobloq SyncLight / DX Light**
USB LED strips, written in Rust. It replaces the Robobloq SyncLight (Electron) app
and talks to the existing USB controller directly, without any driver.

* **True white**: white-balance gains and a colour-correction matrix turn the
  strip's tinted white into neutral white.
* **Faithful colour**: all mixing happens in linear light. sRGB decode, luma-preserving
  saturation, calibration matrix, LED gamma and dithering form one pipeline.
* **Low latency**: DXGI Desktop Duplication with a GPU downscale to a 320x180
  linear-float frame, 0.1 ms of CPU processing per frame, a one-slot mailbox
  (newest frame wins), no queues and no sleeps. Typical extra delay is 1-6 ms,
  set by the number of USB reports per frame (see below).
* **Smooth**: separate attack/release time constants, scene-cut snap, deadband
  and error-diffusion dithering. No flicker, no sudden jumps, no useless frames.
* **Settings**: brightness, saturation, black level, gamma, white balance,
  colour matrix, smoothing, deadband, capture rate, monitor, LED layout,
  USB pacing. TOML file with live reload, plus a settings window and tray icon.
* **Low load**: one process, three threads (capture+colour, USB sender, UI),
  about 0.5% of one CPU core at 50 fps in the 320-pixel path.

See [`docs/architecture.md`](docs/architecture.md) for design decisions and
[`docs/hardware-validation.md`](docs/hardware-validation.md) for the measured
protocol facts on real hardware.

## Supported hardware

| Item | Value |
|---|---|
| Controller | Robobloq "USBHID", USB `1A86:FE07`, interface 0, usage page `0xFF00` |
| Strip | Robobloq SyncLight / DX Light USB monitor strips (reference unit: 66 LEDs, firmware 1.7.4) |
| OS | Windows 10 / 11 (64-bit). Capture uses DXGI Desktop Duplication. |

The controller must be connected directly (no other lighting app may own it).
Close SyncLight, DX Light, OpenRGB, SignalRGB, HyperHDR or Prismatik before
starting GlowSync, otherwise they fight over the HID interface.

## Build

Needs Rust stable (MSVC toolchain, tested with 1.98.1) and the Visual Studio
C++ build tools.

```powershell
cargo build --release
```

Outputs:

* `target\release\glowsync.exe` – the app (settings window + tray icon)
* `target\release\probe.exe` – hardware probe and protocol test tool

Run the unit tests:

```powershell
cargo test
```

## Run

```powershell
.\target\release\glowsync.exe
```

GlowSync is a windowed Windows app: it opens no console (terminal) window.
When you start it from a terminal, the command line options below print into
that terminal.

The first run writes `glowsync.toml` next to the executable. Keep it there,
or pass `--config <path>`. The tray icon (bottom right) has *Show*, *Screen
sync*, *Turn LEDs off* and *Quit*. Quitting always sends a black frame, so the
strip does not stay on the last colour.

By default (**App** tab):
* the close button hides GlowSync to the tray and the app keeps running; quit
  from the tray menu;
* GlowSync starts with Windows, hidden in the tray. This is a per-user entry
  (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `GlowSync`,
  command `"<path>\glowsync.exe" --minimized`). No admin rights are needed.
  Run GlowSync from its new folder after you move the executable.

Command line options:

| Option | Effect |
|---|---|
| `--config <path>` | Use another TOML config file |
| `--headless --seconds N` | No window: screen sync for N seconds and print live statistics (0 = until Ctrl+C) |
| `--solid R,G,B` | With `--headless`: hold one static colour (calibrated, smoothed) |
| `--test-pattern` | With `--headless`: show the LED layout test pattern |
| `--minimized` | Windowed mode: start hidden in the tray (used by the Windows startup entry) |
| `--off` | Send a black frame and exit |

## First setup: LED layout (needed once)

GlowSync reads the LED count from the controller (66 on the reference strip),
but the controller cannot say how the strip is folded around the monitor. Set
that once:

1. Open the **LED layout** tab.
2. Press **Split evenly over 3 sides** (or 4 sides). The layout total must
   match the strip's LED count; the line turns green when it does.
3. Tick **Show layout test pattern**. Seen from the front of the screen, the
   strip shows: **left side red, top side green, right side blue, bottom side
   yellow, very last LED white**.
4. If the colours do not match the sides, change the side counts, the start
   corner or the direction until they do.
5. Untick the test pattern. Screen sync is live again.

If the right and left sides are swapped compared with your eye, the strip is
simply mounted the other way round: pick the other start corner or reverse the
direction.

## True-white and colour calibration

The strip's LEDs have their own white point (often blue-ish or green-ish) that
no software setting in SyncLight can correct. GlowSync corrects it in software:

1. Open the **Calibration** tab and darken the room.
2. Press **White**. The rectangle in the window shows pure sRGB white; the
   strip shows the same colour through the current calibration.
3. Move the **Red / Green / Blue gain** sliders until the wall light looks
   neutral and matches the rectangle. Gains work in linear light, so they hold
   for every brightness.
4. Check **Grey 50%** and **Grey 25%**. If a tint appears only at low light,
   use the **Colour correction matrix** or adjust the LED gamma in the
   *Colour & motion* tab.
5. Press **Back to screen sync**.

Optional, for people with a colorimeter or a colour-accurate phone app: in
**Compute the matrix from measured LED colours**, enter the CIE xy of the LED
red, green, blue and white (measured on the wall), and the target white (D65
for sRGB). GlowSync computes the 3x3 matrix that maps screen colours to the
LED light with the same XYZ. White balance gains reset to 1.

## Auto setup

The **Auto** tab has a one-click **Run screen test + auto config** button. It
covers the chosen monitor with black, greys, white and pure colours for a few
seconds, captures each patch through the real capture path, and compares what
came back with what the screen showed. It then

* reports any patch that does not match (wrong monitor, wrong HDR handling),
* checks that a black screen sends zero to the LEDs (raises the near-black cut
  if the capture reads a leak),
* flips the screen between white and black at 320, 480 and 640 px wide frames,
  measures the real frame rate and CPU time per frame, and picks the widest
  frame that stays under 0.75 ms and gives every LED zone at least 16 pixels,
* sets the capture rate to the measured screen rate, capped at 120 fps so USB
  keeps up on a full-colour frame,
* retries with plain sRGB handling when "HDR auto" gives wrong neutral colours.

Software cannot see the LEDs. The same tab has guided checks for the rest:
the layout test pattern with **Rotate start corner** and **Flip direction**
buttons, a grey-patch white-balance check with **Too blue / Too green /
Too pink / Too yellow** buttons, and an **Immersion** slider (0 = faithful to
the screen; higher adds saturation, slows the fade out and deepens the
near-black cut).

## Tuning colour and motion

| Setting | Default | Meaning |
|---|---|---|
| Brightness | 1.00 | Linear-light scale, 0..1. The controller register stays at 255. |
| Saturation | 1.00 | Around luminance in linear light; 0 = grey, 2 = strong. |
| Black level cut | 0.000 | Linear light below this becomes black (hides dark noise). |
| Ignore bright details | 0.10 | Fraction of the brightest pixels in each zone that is ignored (0..0.5). Small bright objects (cursor, icon, subtitle) then do not take over the zone. |
| Blend with neighbours | 0.25 | Share of each LED's colour that comes from its two neighbours (0..0.8). 0 = each LED keeps its own zone colour. Softens sharp colour edges along the strip. |
| Near-black cutoff | 0.009 | Zones whose brightest channel is below this (linear light) fade smoothly to off. Stops a near-black screen from making the LEDs glow faintly; dark scenes brighter than this are unchanged. 0 = off. |
| LED gamma | 2.20 | Drive = light^(1/gamma). Higher brightens mid-tones. |
| Attack | 60 ms | Time constant toward a brighter colour (in LED output level). |
| Release | 200 ms | Time constant toward a darker colour (fades gently). |
| Scene-cut snap | 0.70 | A per-LED jump above this share of the current full white output skips smoothing. 1.00 = never snap, every change fades. |
| Deadband | 0 | Do not resend a frame until some LED's un-dithered value changes by more than this many 8-bit steps. 0 = every visible change is sent. |
| Dither | on | Error diffusion of 8-bit LED values; removes banding in dark gradients. |
| Immersion | 0.00 | 0 = faithful to the screen. 1 adds 30% saturation, slows attack by 20% and release by 60%, and deepens the near-black cut by half. |

Set **Attack = 0** and **Release = 0** for no smoothing at all (hard cuts).

### Reducing latency further

| Setting | Default | Meaning |
|---|---|---|
| Capture fps | 60 | Limit for screen frames per second. |
| Downscaled frame width | 320 | GPU output width in pixels. Smaller = less PCIe traffic; 160..640. |
| Merge equal neighbours | on | Collapse equal neighbouring LEDs into range records. |
| Pause between reports | 0 us | Extra sleep between the 64-byte USB reports of one frame. |
| Controller brightness | 255 | Hardware register (0x87). Keep at 255. |

Each 64-byte USB report takes about 1 ms on the wire, so a frame costs
`ceil(bytes / 64)` milliseconds. A 66-LED per-LED frame is 337 bytes = 6
reports = 6 ms. A frame where all LEDs share one colour (solid colour, black)
is 1 report = 1 ms. Range merging shrinks the frame when neighbouring zones
match; it saves a report only when the frame drops to 320 bytes or fewer
(62 ranges or fewer).

## Troubleshooting

* **"Strip not connected"** – check the USB cable and that no other app owns
  the strip. `probe info` should print LED count and firmware.
* **"Layout: N LEDs configured but the strip reports M"** – fix the side counts.
* **Colours look wrong on one side** – the layout is wrong; use the test pattern.
* **Torn or missing colour blocks** – raise *Pause between reports* to 500-1000 us.
* **White still tinted** – repeat the calibration with the room darker; use
  the matrix section for a stronger correction (for example to lower blue and
  green in a strongly blue-white strip, or an LED white far from D65).
* **HDR games wash out or look dark** – leave HDR handling on `auto`. It reads
  the desktop SDR white level from Windows and maps scRGB / HDR10 to linear
  light. This path was written against the DXGI specification and could not be
  tested on an HDR display here (the test PC is SDR).
* **Screen is locked or display mode changes** – duplication restarts by itself.

## Hardware probe

`probe.exe` uses the same protocol code as the app:

| Command | Effect |
|---|---|
| `probe list` | List Robobloq HID interfaces |
| `probe info [--raw]` | `readDeviceInfo` (safe, no LED change) and raw reply |
| `probe solid R G B` | Solid colour for 3 s, then off |
| `probe gradient` | Per-LED gradient (tests full-size frames) |
| `probe ranges` | 3-range record pattern (tests range merging) |
| `probe bench --kind per-led\|merged` | Frame timing and fps |
| `probe pacing` | Write time for different inter-report delays |
| `probe off` | Black frame |

## Project layout

```
src/protocol.rs      RB / SC frame encoding, checksums, device-info parsing (pure, tested)
src/device/hid.rs    HID transport for 1A86:FE07
src/color.rs         sRGB transfer, Mat3, CIE xy helpers
src/calibration.rs   white balance, CCM, measurements -> matrix, gamma
src/sampling.rs      layout -> LED placements -> screen zone rectangles
src/pipeline.rs      per-frame linear-light processing, smoothing, quantise
src/config.rs        TOML config with defaults, clamping, validation
src/capture.rs       DXGI Desktop Duplication + GPU downscale + HDR (Windows)
src/engine.rs        capture thread, sender thread, one-slot mailbox, stats
src/ui.rs            egui settings window, calibration wizard, tray icon
src/bin/glowsync.rs  main entry point (GUI / headless / off)
src/bin/probe.rs     hardware probe tool
```

## Credits and references

The protocol was reconstructed by the community (OpenRGB, HyperHDR, OpenDX,
ambibox-led-ambilight, FallenLight). GlowSync is an independent implementation
written from those public protocol notes and checked on real hardware; no code
from those projects is used. Not affiliated with Robobloq.

## License

MIT
