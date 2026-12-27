//! Per-frame colour pipeline: sample zones -> linear-light processing ->
//! calibration -> temporal smoothing -> quantise -> per-LED 8-bit colours.
//!
//! Order of operations (linear light until the smoothing step):
//!
//! 1. Sample each LED zone: encode every pixel to output drive (linear ^
//!    1/gamma), drop the brightest `detail_reject` fraction by luminance and
//!    average the rest in drive space. Then blend each LED with its two
//!    neighbours (`led_blend`) and convert the mean back to linear. A small
//!    bright object (cursor, icon, subtitle) cannot take over a zone.
//! 2. Hue-preserving clamp to 0..1 (HDR highlights and overshoot are scaled
//!    down together, so hue does not shift).
//! 3. Black level cut: `c = max(0, (c - b) / (1 - b))`.
//! 4. Saturation around luminance: `c = Y + (c - Y) * s`, then clamp.
//! 5. Calibration matrix (`ccm * diag(wb)`) -> linear LED light, clamp.
//! 6. Brightness multiply.
//! 7. LED gamma: `drive = light^(1/gamma)`. Near-black toe: a zone whose
//!    brightest source channel is below `black_toe` is faded toward off (zero
//!    at a third of the threshold), so a black screen keeps the LEDs dark.
//!    The persisting gamma lift of tiny source values is what made a black
//!    screen glow faintly green.
//! 8. Temporal smoothing of the drive value with separate attack/release time
//!    constants and a snap threshold for scene cuts. Smoothing after gamma
//!    makes every step of a fade look equal to the eye: no fast jump out of
//!    black followed by a slow creep.
//! 9. Quantise to 8-bit with optional error-diffusion dithering.
//! 10. Deadband: skip the USB frame when no LED changed enough. The test uses
//!     the un-dithered value, so ±1 dither chatter alone never resends.

use std::time::Instant;

use crate::color::{LUMA, Mat3, clip_preserve_hue};
use crate::config::Config;
use crate::sampling::ZoneMap;

/// One captured frame after GPU conversion: linear sRGB, RGBA f32.
#[derive(Debug, Clone)]
pub struct LinearFrame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl LinearFrame {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0.0; width * height * 4],
        }
    }
}

/// Compiled parameters for the hot path, derived from [`Config`].
#[derive(Debug, Clone)]
pub struct PipelineParams {
    pub matrix: Mat3,
    pub inv_gamma: f32,
    pub brightness: f32,
    pub saturation: f32,
    pub black_level: f32,
    /// Near-black toe in source linear light (0 = off).
    pub black_toe: f32,
    /// Fraction of the brightest pixels in each zone that is ignored (0..0.5).
    pub detail_reject: f32,
    /// Share of each LED's output drive that comes from its two neighbours
    /// (0..0.8). 0 = every LED keeps its own zone colour.
    pub led_blend: f32,
    /// Seconds. 0 = instant.
    pub attack_tau: f32,
    pub release_tau: f32,
    /// A per-LED jump larger than this share (0..1) of the current full-white
    /// output drive snaps at once. 1.0 = never snap.
    pub snap_delta: f32,
    pub deadband: u8,
    pub dither: bool,
    pub merge_ranges: bool,
}

impl PipelineParams {
    pub fn from_config(cfg: &Config) -> Self {
        let mut cal = cfg.calibration.clone();
        cal.sanitize();
        // Immersion (0 = faithful): a little more saturation, a slower fade
        // out and a deeper near-black cut. 0 leaves every value untouched.
        let imm = cfg.color.immersion.clamp(0.0, 1.0);
        Self {
            matrix: cal.matrix(),
            inv_gamma: 1.0 / cal.gamma,
            brightness: cfg.color.brightness.clamp(0.0, 1.0),
            saturation: (cfg.color.saturation.clamp(0.0, 3.0) * (1.0 + 0.30 * imm)).clamp(0.0, 3.0),
            black_level: cfg.color.black_level.clamp(0.0, 0.2),
            black_toe: (cfg.color.black_toe.clamp(0.0, 0.05) * (1.0 + 0.5 * imm)).min(0.05),
            detail_reject: cfg.color.detail_reject.clamp(0.0, 0.5),
            led_blend: cfg.color.led_blend.clamp(0.0, 0.8),
            attack_tau: cfg.smoothing.attack_ms.max(0.0) * (1.0 + 0.20 * imm) / 1000.0,
            release_tau: cfg.smoothing.release_ms.max(0.0) * (1.0 + 0.60 * imm) / 1000.0,
            snap_delta: cfg.smoothing.snap_delta.max(0.0),
            deadband: cfg.smoothing.deadband,
            dither: cfg.smoothing.dither,
            merge_ranges: cfg.device.merge_ranges,
        }
    }

    pub fn smoothing_enabled(&self) -> bool {
        self.attack_tau > 0.0 || self.release_tau > 0.0
    }

    /// Process one per-LED linear sRGB colour directly (no capture frame).
    /// Used by tests, the calibration preview and the static-colour mode.
    pub fn calibrate_color(&self, srgb_linear: [f32; 3]) -> [u8; 3] {
        let mut lit = self.light_from_source(srgb_linear);
        let toe = toe_factor(srgb_linear, self.black_toe);
        lit = [lit[0] * self.brightness * toe, lit[1] * self.brightness * toe, lit[2] * self.brightness * toe];
        [
            quantise_one(lit[0], self.inv_gamma, 0.0),
            quantise_one(lit[1], self.inv_gamma, 0.0),
            quantise_one(lit[2], self.inv_gamma, 0.0),
        ]
    }

    /// Steps 2..6 of the pipeline: source linear sRGB -> linear LED light target.
    #[inline]
    pub fn light_from_source(&self, src: [f32; 3]) -> [f32; 3] {
        let mut c = clip_preserve_hue(src);
        if self.black_level > 0.0 {
            let b = self.black_level;
            let scale = 1.0 / (1.0 - b);
            c = [((c[0] - b) * scale).max(0.0), ((c[1] - b) * scale).max(0.0), ((c[2] - b) * scale).max(0.0)];
        }
        if (self.saturation - 1.0).abs() > 1e-6 {
            let y = c[0] * LUMA[0] + c[1] * LUMA[1] + c[2] * LUMA[2];
            c = [
                y + (c[0] - y) * self.saturation,
                y + (c[1] - y) * self.saturation,
                y + (c[2] - y) * self.saturation,
            ];
        }
        clip_preserve_hue(self.matrix.apply(c))
    }
}

/// Low-end toe: 1 at or above `toe`, 0 at or below one third of it, quartic in
/// between, measured on the brightest source channel. It removes the faint
/// output that brightness + gamma would otherwise give to a near-black screen
/// (video black at sRGB ~16 maps to ~10 LED codes without it), without
/// touching dark scenes whose zones are brighter than `toe`.
#[inline]
fn toe_factor(src: [f32; 3], toe: f32) -> f32 {
    if toe <= 0.0 {
        return 1.0;
    }
    let m = src[0].max(src[1]).max(src[2]);
    if m >= toe {
        return 1.0;
    }
    let lo = toe / 3.0;
    if m <= lo {
        return 0.0;
    }
    let t = (m - lo) / (toe - lo);
    t * t * t * t
}

#[inline]
fn quantise_one(light: f32, inv_gamma: f32, err: f32) -> u8 {
    let drive = light.clamp(0.0, 1.0).powf(inv_gamma);
    (drive * 255.0 + err).round().clamp(0.0, 255.0) as u8
}

/// Result of one pipeline run.
pub enum FrameOut {
    /// New colours to send over USB.
    Send,
    /// Nothing changed enough to justify a USB frame.
    Skip,
}

/// Stateful per-frame processor.
pub struct FrameProcessor {
    zones: ZoneMap,
    led_count: usize,
    /// Per-LED smoothing state in output drive (0..1, after gamma).
    smooth: Vec<[f32; 3]>,
    /// Per-LED quantisation error (error-diffusion dithering).
    err: Vec<[f32; 3]>,
    /// Un-dithered 8-bit codes of the last frame sent. The deadband test uses
    /// these, so ±1 dither chatter alone never triggers a resend.
    last_plain: Vec<[u8; 3]>,
    has_sent: bool,
    has_time: bool,
    last_time: Instant,
    // Scratch buffers.
    zone_lin: Vec<[f32; 3]>,
    /// Per-zone mean drive colour (0..1, after gamma) before neighbour blend.
    zone_drive: Vec<[f32; 3]>,
    out: Vec<[u8; 3]>,
    plain: Vec<[u8; 3]>,
    /// (luminance, drive RGB) of the pixels of the zone being sampled.
    pixels: Vec<(f32, [f32; 3])>,
    pub frames_in: u64,
    pub frames_out: u64,
}

impl FrameProcessor {
    pub fn new(zones: ZoneMap) -> Self {
        let n = zones.rects.len();
        Self {
            zones,
            led_count: n,
            smooth: vec![[0.0; 3]; n],
            err: vec![[0.0; 3]; n],
            last_plain: vec![[0u8; 3]; n],
            has_sent: false,
            has_time: false,
            last_time: Instant::now(),
            zone_lin: vec![[0.0; 3]; n],
            zone_drive: vec![[0.0; 3]; n],
            out: vec![[0u8; 3]; n],
            plain: vec![[0u8; 3]; n],
            pixels: Vec::new(),
            frames_in: 0,
            frames_out: 0,
        }
    }

    pub fn led_count(&self) -> usize {
        self.led_count
    }

    pub fn zone_map(&self) -> &ZoneMap {
        &self.zones
    }

    /// Replace the zone map (layout or frame size changed) and start fresh:
    /// the next frame is sent at once with no smoothing history.
    pub fn rebuild(&mut self, zones: ZoneMap) {
        let n = zones.rects.len();
        *self = FrameProcessor::new(zones);
        debug_assert_eq!(self.led_count, n);
    }

    /// Forget smoothing and deadband state; the next frame snaps through.
    pub fn reset(&mut self) {
        self.smooth.iter_mut().for_each(|c| *c = [0.0; 3]);
        self.err.iter_mut().for_each(|c| *c = [0.0; 3]);
        self.has_sent = false;
        self.has_time = false;
    }

    /// Colours of the last processed frame.
    pub fn colors(&self) -> &[[u8; 3]] {
        &self.out
    }

    /// Fill `out` with an all-black frame and reset state so the next real
    /// frame is sent without smoothing.
    pub fn black(&mut self) -> &[[u8; 3]] {
        self.out.iter_mut().for_each(|c| *c = [0, 0, 0]);
        self.reset();
        &self.out
    }

    /// Sample each LED zone: trimmed, perceptual mean of its pixels.
    ///
    /// Every pixel is encoded to output drive (`linear ^ inv_gamma`), because
    /// that is what the LED level means to the eye. The brightest `reject`
    /// fraction of the zone (by linear luminance) is dropped and the rest are
    /// averaged in drive space. Each LED is then blended with its two
    /// neighbours along the strip (`own * (1 - blend) + (prev + next) *
    /// blend / 2`, the strip ends clamp to themselves). Finally the mean is
    /// converted back to linear, so the rest of the pipeline is unchanged. A
    /// small bright object (cursor, icon, subtitle) cannot take over the
    /// zone, a sharp colour edge softens, and a uniform zone keeps its exact
    /// colour.
    fn sample(&mut self, frame: &LinearFrame, inv_gamma: f32, reject: f32, blend: f32) {
        debug_assert_eq!(frame.width, self.zones.width);
        debug_assert_eq!(frame.height, self.zones.height);
        let stride = frame.width;
        let data = &frame.data;
        let gamma = 1.0 / inv_gamma;
        let reject = reject.clamp(0.0, 0.5);
        for (i, r) in self.zones.rects.iter().enumerate() {
            self.pixels.clear();
            for y in r.y0..r.y1 {
                let row = y * stride;
                let mut idx = (row + r.x0) * 4;
                for _ in r.x0..r.x1 {
                    let lin = [data[idx].max(0.0), data[idx + 1].max(0.0), data[idx + 2].max(0.0)];
                    let lum = lin[0] * LUMA[0] + lin[1] * LUMA[1] + lin[2] * LUMA[2];
                    self.pixels.push((
                        lum,
                        [lin[0].powf(inv_gamma), lin[1].powf(inv_gamma), lin[2].powf(inv_gamma)],
                    ));
                    idx += 4;
                }
            }
            let n = self.pixels.len();
            // Never drop every pixel of a tiny zone (1x1 zones stay as they are).
            let drop = ((n as f32 * reject).floor() as usize).min(n.saturating_sub(1));
            let keep = n - drop;
            if keep < n {
                // Partition so that pixels[..keep] holds the keep dimmest pixels.
                self.pixels.select_nth_unstable_by(keep, |a, b| a.0.total_cmp(&b.0));
            }
            let mut sum = [0.0f32; 3];
            for &(_, e) in &self.pixels[..keep] {
                sum[0] += e[0];
                sum[1] += e[1];
                sum[2] += e[2];
            }
            let inv = 1.0 / keep.max(1) as f32;
            self.zone_drive[i] = [sum[0] * inv, sum[1] * inv, sum[2] * inv];
        }

        // Spatial blend: share each LED's colour with its two neighbours.
        let n = self.led_count;
        let blend = blend.clamp(0.0, 0.8);
        for i in 0..n {
            let own = self.zone_drive[i];
            let blended = if blend > 0.0 && n > 1 {
                let prev = self.zone_drive[i.saturating_sub(1)];
                let next = self.zone_drive[(i + 1).min(n - 1)];
                let half = 0.5 * blend;
                [
                    own[0] * (1.0 - blend) + (prev[0] + next[0]) * half,
                    own[1] * (1.0 - blend) + (prev[1] + next[1]) * half,
                    own[2] * (1.0 - blend) + (prev[2] + next[2]) * half,
                ]
            } else {
                own
            };
            self.zone_lin[i] = [
                blended[0].powf(gamma),
                blended[1].powf(gamma),
                blended[2].powf(gamma),
            ];
        }
    }

    /// Run the pipeline on one captured frame.
    pub fn process_frame(&mut self, frame: &LinearFrame, now: Instant, p: &PipelineParams) -> FrameOut {
        self.sample(frame, p.inv_gamma, p.detail_reject, p.led_blend);
        self.finish(now, p)
    }

    /// Run the pipeline with every zone set to one constant linear sRGB colour.
    pub fn process_solid(&mut self, srgb_linear: [f32; 3], now: Instant, p: &PipelineParams) -> FrameOut {
        self.zone_lin.iter_mut().for_each(|c| *c = srgb_linear);
        self.finish(now, p)
    }

    fn finish(&mut self, now: Instant, p: &PipelineParams) -> FrameOut {
        self.frames_in += 1;
        let n = self.led_count;
        let dt = if self.has_time {
            now.saturating_duration_since(self.last_time).as_secs_f32().clamp(0.0002, 0.25)
        } else {
            0.0
        };
        self.last_time = now;
        self.has_time = true;

        let smoothing = p.smoothing_enabled();
        let a_attack = if p.attack_tau > 0.0 { 1.0 - (-dt / p.attack_tau).exp() } else { 1.0 };
        let a_release = if p.release_tau > 0.0 { 1.0 - (-dt / p.release_tau).exp() } else { 1.0 };
        // Scene-cut threshold as a share of the current full-white output
        // drive, so the slider works at every brightness (1.0 = never snap).
        let snap_limit = p.snap_delta * p.brightness.clamp(0.0, 1.0).powf(p.inv_gamma);

        for i in 0..n {
            let light = p.light_from_source(self.zone_lin[i]);
            // Target output drive (0..1) after brightness and LED gamma, with
            // the near-black toe so a black screen stays truly dark.
            let toe = toe_factor(self.zone_lin[i], p.black_toe);
            let mut target = [0.0f32; 3];
            for c in 0..3 {
                target[c] = (light[c] * p.brightness).clamp(0.0, 1.0).powf(p.inv_gamma) * toe;
            }
            let state = if smoothing && self.has_sent {
                let s = self.smooth[i];
                let d = [target[0] - s[0], target[1] - s[1], target[2] - s[2]];
                let jump = d[0].abs().max(d[1].abs()).max(d[2].abs());
                if jump > snap_limit || dt == 0.0 {
                    target
                } else {
                    let mut next = [0.0f32; 3];
                    for c in 0..3 {
                        let a = if d[c] > 0.0 { a_attack } else { a_release };
                        next[c] = s[c] + d[c] * a;
                    }
                    next
                }
            } else {
                target
            };
            self.smooth[i] = state;

            let mut q = [0u8; 3];
            let mut plain = [0u8; 3];
            for c in 0..3 {
                let v = state[c].clamp(0.0, 1.0) * 255.0;
                plain[c] = v.round().clamp(0.0, 255.0) as u8;
                let dv = v + if p.dither { self.err[i][c] } else { 0.0 };
                let rounded = dv.round().clamp(0.0, 255.0);
                q[c] = rounded as u8;
                self.err[i][c] = if p.dither { (dv - rounded).clamp(-1.0, 1.0) } else { 0.0 };
            }
            self.out[i] = q;
            self.plain[i] = plain;
        }

        // Deadband: skip when every LED's un-dithered value is within the
        // deadband of what the strip already shows.
        let mut max_delta = 0u8;
        if self.has_sent {
            for i in 0..n {
                for c in 0..3 {
                    let d = self.plain[i][c].abs_diff(self.last_plain[i][c]);
                    if d > max_delta {
                        max_delta = d;
                    }
                }
            }
        }
        if self.has_sent && max_delta <= p.deadband {
            return FrameOut::Skip;
        }
        self.last_plain.copy_from_slice(&self.plain);
        self.has_sent = true;
        self.frames_out += 1;
        FrameOut::Send
    }
}

/// Wire colours for a layout test: left red, top green, right blue, bottom
/// yellow, and the last LED white. Bypasses calibration on purpose.
pub fn layout_test_pattern(total: u16, left: u16, top: u16, right: u16) -> Vec<[u8; 3]> {
    let n = total as usize;
    let mut out = vec![[0u8; 3]; n];
    let l = left as usize;
    let t = top as usize;
    let r = right as usize;
    for (i, c) in out.iter_mut().enumerate() {
        *c = if i < l {
            [255, 0, 0]
        } else if i < l + t {
            [0, 255, 0]
        } else if i < l + t + r {
            [0, 0, 255]
        } else {
            [255, 255, 0]
        };
    }
    if let Some(last) = out.last_mut() {
        *last = [255, 255, 255];
    }
    out
}

/// Linear sRGB of an 8-bit screen colour.
pub fn srgb8_linear(c: [u8; 3]) -> [f32; 3] {
    [
        crate::color::srgb8_to_linear(c[0]),
        crate::color::srgb8_to_linear(c[1]),
        crate::color::srgb8_to_linear(c[2]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::Calibration;
    use crate::config::{ColorConfig, SmoothingConfig};
    use crate::sampling::{Direction, LayoutConfig, PixelRect, StartCorner};

    fn params(cal: Calibration, color: ColorConfig, smoothing: SmoothingConfig) -> PipelineParams {
        let mut cfg = Config::default();
        cfg.calibration = cal;
        cfg.color = color;
        cfg.smoothing = smoothing;
        PipelineParams::from_config(&cfg)
    }

    fn neutral() -> PipelineParams {
        params(
            Calibration::default(),
            ColorConfig { led_blend: 0.0, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, snap_delta: 0.4, deadband: 0, dither: false },
        )
    }

    #[test]
    fn white_through_default_calibration_is_white() {
        let p = neutral();
        assert_eq!(p.calibrate_color([1.0, 1.0, 1.0]), [255, 255, 255]);
        assert_eq!(p.calibrate_color([0.0, 0.0, 0.0]), [0, 0, 0]);
        // 50% linear light with gamma 2.2 -> 0.5^(1/2.2) = 0.7297 -> 186
        let mid = p.calibrate_color([0.5, 0.5, 0.5]);
        assert_eq!(mid, [186, 186, 186]);
    }

    #[test]
    fn white_balance_gains_fix_a_tinted_white() {
        // A strip whose white leans blue: cut blue, lift red.
        let cal = Calibration { wb: [1.0, 1.0, 0.8], ..Calibration::default() };
        let p = params(cal, ColorConfig::default(), SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, deadband: 0, dither: false, snap_delta: 0.4 });
        let out = p.calibrate_color([1.0, 1.0, 1.0]);
        // blue light 0.8 -> drive 0.8^(1/2.2) = 0.9036 -> 230
        assert_eq!(out, [255, 255, 230]);
    }

    #[test]
    fn brightness_scales_in_linear_light() {
        let p = params(
            Calibration::default(),
            ColorConfig { brightness: 0.5, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, deadband: 0, dither: false, snap_delta: 0.4 },
        );
        // 1.0 * 0.5 = 0.5 linear -> 186 with gamma 2.2
        assert_eq!(p.calibrate_color([1.0, 1.0, 1.0]), [186, 186, 186]);
    }

    #[test]
    fn saturation_is_luma_preserving_and_balanced() {
        let base = ColorConfig::default();
        let sat2 = ColorConfig { saturation: 2.0, ..base.clone() };
        let grey = [0.3f32, 0.3, 0.3];
        let p0 = params(Calibration::default(), base, SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, deadband: 0, dither: false, snap_delta: 0.4 });
        let p1 = params(Calibration::default(), sat2, SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, deadband: 0, dither: false, snap_delta: 0.4 });
        // Grey has no saturation to change.
        assert_eq!(p0.light_from_source(grey), p1.light_from_source(grey));
        // A muted red gets more saturated, and luminance Y is preserved.
        let c = [0.4f32, 0.2, 0.2];
        let a = p0.light_from_source(c);
        let b = p1.light_from_source(c);
        let ya = a[0] * LUMA[0] + a[1] * LUMA[1] + a[2] * LUMA[2];
        let yb = b[0] * LUMA[0] + b[1] * LUMA[1] + b[2] * LUMA[2];
        assert!((ya - yb).abs() < 1e-5);
        assert!((b[0] - b[1]) > (a[0] - a[1]));
        assert_eq!(p0.light_from_source([1.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
        let grey01 = p0.light_from_source([1.0, 1.0, 1.0]);
        for ch in grey01 {
            assert!((ch - 1.0).abs() < 1e-5);
        }
        let _ = p0.calibrate_color(c);
    }

    #[test]
    fn hue_is_preserved_when_out_of_gamut() {
        let p = neutral();
        let out = p.light_from_source([3.0, 1.5, 0.0]);
        assert!((out[0] - 1.0).abs() < 1e-5);
        assert!((out[1] - 0.5).abs() < 1e-5);
        assert_eq!(out[2], 0.0);
    }

    #[test]
    fn black_level_cuts_dark_noise_and_rescales() {
        let p = params(
            Calibration::default(),
            ColorConfig { black_level: 0.1, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, deadband: 0, dither: false, snap_delta: 0.4 },
        );
        assert_eq!(p.light_from_source([0.05, 0.05, 0.05]), [0.0, 0.0, 0.0]);
        let full = p.light_from_source([1.0, 1.0, 1.0]);
        for ch in full {
            assert!((ch - 1.0).abs() < 1e-5);
        }
        let mid = p.light_from_source([0.55, 0.55, 0.55]);
        assert!((mid[0] - 0.5).abs() < 1e-5);
    }

    fn two_zone_processor() -> FrameProcessor {
        let layout = LayoutConfig { left: 1, top: 0, right: 1, bottom: 0, start: StartCorner::BottomLeft, direction: Direction::Clockwise, depth: 0.5, inset: 0.0 };
        let zones = ZoneMap::build(&layout, 2, 2, 1).unwrap();
        FrameProcessor::new(zones)
    }

    fn frame(px: [[f32; 3]; 2]) -> LinearFrame {
        LinearFrame {
            width: 2,
            height: 1,
            data: vec![
                px[0][0], px[0][1], px[0][2], 1.0, px[1][0], px[1][1], px[1][2], 1.0,
            ],
        }
    }

    #[test]
    fn frame_sampling_maps_left_and_right_zones() {
        let mut proc = two_zone_processor();
        let p = neutral();
        // Left pixel full red, right pixel full blue.
        let f = frame([[1.0, 0.0, 0.0], [0.0, 0.0, 1.0]]);
        let t = Instant::now();
        assert!(matches!(proc.process_frame(&f, t, &p), FrameOut::Send));
        // LED 1 is left (red), LED 2 is right side bottom (blue).
        assert_eq!(proc.colors(), &[[255, 0, 0], [0, 0, 255]]);
    }

    #[test]
    fn deadband_skips_unchanged_frames() {
        let mut proc = two_zone_processor();
        let p = neutral();
        let f = frame([[0.2, 0.2, 0.2], [0.2, 0.2, 0.2]]);
        let t0 = Instant::now();
        assert!(matches!(proc.process_frame(&f, t0, &p), FrameOut::Send));
        let t1 = t0 + std::time::Duration::from_millis(16);
        assert!(matches!(proc.process_frame(&f, t1, &p), FrameOut::Skip));
        // Big change is sent.
        let f2 = frame([[1.0, 1.0, 1.0], [1.0, 1.0, 1.0]]);
        assert!(matches!(proc.process_frame(&f2, t1, &p), FrameOut::Send));
    }

    #[test]
    fn smoothing_follows_attack_and_release() {
        let mut proc = two_zone_processor();
        let p = params(
            Calibration::default(),
            ColorConfig::default(),
            SmoothingConfig { attack_ms: 50.0, release_ms: 200.0, snap_delta: 5.0, deadband: 0, dither: false },
        );
        let t0 = Instant::now();
        let black = frame([[0.0; 3], [0.0; 3]]);
        let white = frame([[1.0; 3], [1.0; 3]]);
        assert!(matches!(proc.process_frame(&black, t0, &p), FrameOut::Send));
        assert_eq!(proc.colors()[0], [0, 0, 0]);
        // After one 50 ms step the output drive should be 1 - e^-1 = 63% of
        // the way to white (smoothing runs after gamma, in drive space).
        proc.process_frame(&white, t0 + std::time::Duration::from_millis(50), &p);
        let drive = 1.0 - (-1.0f32).exp();
        let expect = quantise_one(drive, 1.0, 0.0);
        assert_eq!(proc.colors()[0][1], expect);
        // The interior state really is the exponential value, not the target.
        assert!((proc.smooth[0][1] - drive).abs() < 1e-4, "{}", proc.smooth[0][1]);
    }

    #[test]
    fn fade_out_of_black_is_even_in_output_drive() {
        // Black -> white fade, brightness 1, tau 100 ms, 16 ms frame: the
        // first step is 1 - e^-0.16 = 15% of the range (~38 codes). Smoothing
        // linear light before gamma would jump to 107 codes on the very same
        // frame and then crawl, which reads as a pop followed by a slow fade.
        let mut proc = two_zone_processor();
        let p = params(
            Calibration::default(),
            ColorConfig { brightness: 1.0, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 100.0, release_ms: 200.0, snap_delta: 1.5, deadband: 0, dither: false },
        );
        let t0 = Instant::now();
        let black = frame([[0.0; 3], [0.0; 3]]);
        let white = frame([[1.0; 3], [1.0; 3]]);
        assert!(matches!(proc.process_frame(&black, t0, &p), FrameOut::Send));
        assert!(matches!(proc.process_frame(&white, t0 + std::time::Duration::from_millis(16), &p), FrameOut::Send));
        let expected = ((1.0 - (-0.16f32).exp()) * 255.0).round() as u8;
        assert_eq!(proc.colors()[0][1], expected);
        assert!(proc.colors()[0][1] < 50, "first fade step is {} codes", proc.colors()[0][1]);
    }

    fn one_zone_proc() -> FrameProcessor {
        let zones = ZoneMap {
            rects: vec![PixelRect { x0: 0, y0: 0, x1: 10, y1: 10 }],
            width: 10,
            height: 10,
        };
        FrameProcessor::new(zones)
    }

    fn grey_frame(level: f32, spot: bool) -> LinearFrame {
        let mut f = LinearFrame::new(10, 10);
        for y in 0..10 {
            for x in 0..10 {
                let v = if spot && (4..7).contains(&x) && (4..7).contains(&y) { 1.0 } else { level };
                let i = (y * 10 + x) * 4;
                f.data[i] = v;
                f.data[i + 1] = v;
                f.data[i + 2] = v;
                f.data[i + 3] = 1.0;
            }
        }
        f
    }

    #[test]
    fn small_bright_object_does_not_take_over_the_zone() {
        // A 10x10 zone of dark grey with a 3x3 white spot (9% of the zone).
        // Linear-light averaging would lift the LED from 43 to 93 of 255;
        // the trimmed perceptual mean ignores the spot completely.
        let mut proc = one_zone_proc();
        let p = params(
            Calibration::default(),
            ColorConfig { detail_reject: 0.10, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, snap_delta: 0.4, deadband: 0, dither: false },
        );
        let t = Instant::now();
        proc.process_frame(&grey_frame(0.02, false), t, &p);
        let plain = proc.colors()[0];
        // 0.02 linear -> drive 0.02^(1/2.2) = 0.169 -> 43
        assert_eq!(plain, [43, 43, 43]);
        proc.process_frame(&grey_frame(0.02, true), t + std::time::Duration::from_millis(16), &p);
        assert_eq!(proc.colors()[0], plain, "bright spot changed the LED");
    }

    #[test]
    fn uniform_zone_keeps_its_colour_with_detail_rejection() {
        let mut proc = one_zone_proc();
        let p = params(
            Calibration::default(),
            ColorConfig { detail_reject: 0.30, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, snap_delta: 0.4, deadband: 0, dither: false },
        );
        proc.process_frame(&grey_frame(0.5, false), Instant::now(), &p);
        // 0.5 linear -> drive 0.5^(1/2.2) = 0.7297 -> 186; dropping 30% of
        // equal pixels changes nothing.
        assert_eq!(proc.colors()[0], [186, 186, 186]);
    }

    #[test]
    fn neighbour_blending_softens_a_sharp_edge() {
        // Three 1-pixel zones in a row: white, black, black.
        let zones = ZoneMap {
            rects: vec![
                PixelRect { x0: 0, y0: 0, x1: 1, y1: 1 },
                PixelRect { x0: 1, y0: 0, x1: 2, y1: 1 },
                PixelRect { x0: 2, y0: 0, x1: 3, y1: 1 },
            ],
            width: 3,
            height: 1,
        };
        let mut f = LinearFrame::new(3, 1);
        f.data[0..3].fill(1.0);
        f.data[3] = 1.0;
        f.data[4..12].fill(0.0);
        f.data[7] = 1.0;
        f.data[8..11].fill(0.0);
        f.data[11] = 1.0;
        let smooth = SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, snap_delta: 0.4, deadband: 0, dither: false };
        let t = Instant::now();

        // Blend 0.5: LED 1 = 0.5*1 + 0.5*avg(1, 0) = 0.75 -> 191;
        // LED 2 = 0.5*0 + 0.5*avg(1, 0) = 0.25 -> 64; LED 3 = 0.
        let mut proc = FrameProcessor::new(zones.clone());
        let p = params(Calibration::default(), ColorConfig { led_blend: 0.5, ..ColorConfig::default() }, smooth.clone());
        proc.process_frame(&f, t, &p);
        assert_eq!(proc.colors(), &[[191, 191, 191], [64, 64, 64], [0, 0, 0]]);

        // Blend 0: each LED keeps its own zone colour.
        let mut proc = FrameProcessor::new(zones);
        let p = params(Calibration::default(), ColorConfig { led_blend: 0.0, ..ColorConfig::default() }, smooth);
        proc.process_frame(&f, t, &p);
        assert_eq!(proc.colors(), &[[255, 255, 255], [0, 0, 0], [0, 0, 0]]);
    }

    #[test]
    fn scene_cut_snap_scales_with_brightness() {
        // Brightness below the snap threshold: the old absolute check could
        // never fire. Now snap_delta is a share of the full-white output
        // drive (brightness 0.15, gamma 2.2 -> 0.422), so 0.5 -> 0.211.
        let mut proc = two_zone_processor();
        let p = params(
            Calibration::default(),
            ColorConfig { brightness: 0.15, led_blend: 0.0, ..ColorConfig::default() },
            SmoothingConfig { attack_ms: 500.0, release_ms: 500.0, snap_delta: 0.5, deadband: 0, dither: false },
        );
        let t0 = Instant::now();
        let black = frame([[0.0; 3], [0.0; 3]]);
        let white = frame([[1.0; 3], [1.0; 3]]);
        assert!(matches!(proc.process_frame(&black, t0, &p), FrameOut::Send));
        // Full-white cut: jump 0.422 > 0.211 -> snaps at once.
        proc.process_frame(&white, t0 + std::time::Duration::from_millis(16), &p);
        assert_eq!(proc.colors()[0][0], 108, "full-white cut should snap");

        // Dim scene (light 0.05 -> drive 0.108): jump 0.108 < 0.211 -> fades.
        let mut proc = two_zone_processor();
        assert!(matches!(proc.process_frame(&black, t0, &p), FrameOut::Send));
        let dim = frame([[0.05, 0.05, 0.05], [0.05, 0.05, 0.05]]);
        proc.process_frame(&dim, t0 + std::time::Duration::from_millis(16), &p);
        assert!(proc.colors()[0][0] < 10, "dim change should fade, got {}", proc.colors()[0][0]);
    }

    #[test]
    fn near_black_screen_goes_dark_and_dark_scenes_stay_lit() {
        let smooth = SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, snap_delta: 1.0, deadband: 0, dither: false };
        let p_toe = params(
            Calibration::default(),
            ColorConfig { black_toe: 0.009, led_blend: 0.0, ..ColorConfig::default() },
            smooth.clone(),
        );
        let p_plain = params(
            Calibration::default(),
            ColorConfig { black_toe: 0.0, led_blend: 0.0, ..ColorConfig::default() },
            smooth,
        );
        let t = Instant::now();
        // Screen black and video black down to sRGB 16 (linear 0.0052): LEDs off.
        for level in [0.0f32, 0.0005, 0.002, 0.0052] {
            let mut proc = one_zone_proc();
            proc.process_frame(&grey_frame(level, false), t, &p_toe);
            assert_eq!(proc.colors()[0], [0, 0, 0], "level {level} should be off");
        }
        // sRGB ~20 (linear 0.0075): faded well below the plain output.
        let mut a = one_zone_proc();
        let mut b = one_zone_proc();
        a.process_frame(&grey_frame(0.0075, false), t, &p_toe);
        b.process_frame(&grey_frame(0.0075, false), t, &p_plain);
        assert!(a.colors()[0][0] * 2 < b.colors()[0][0], "near-black should fade: {:?} vs {:?}", a.colors()[0], b.colors()[0]);
        // A dark scene zone above the toe (linear 0.05, screen sRGB ~63) is unchanged.
        let mut a = one_zone_proc();
        let mut b = one_zone_proc();
        a.process_frame(&grey_frame(0.05, false), t, &p_toe);
        b.process_frame(&grey_frame(0.05, false), t, &p_plain);
        assert_eq!(a.colors()[0], b.colors()[0]);
        assert!(a.colors()[0][0] > 55, "dark scene should stay lit, got {:?}", a.colors()[0]);
    }

    #[test]
    fn dither_chatter_alone_does_not_resend() {
        let mut proc = two_zone_processor();
        let p = params(
            Calibration::default(),
            ColorConfig::default(),
            SmoothingConfig { attack_ms: 0.0, release_ms: 0.0, snap_delta: 0.4, deadband: 1, dither: true },
        );
        // A mid grey whose 8-bit drive is fractional, so dither alternates codes.
        let c = [0.21f32, 0.21, 0.21];
        let f = frame([c, c]);
        let t0 = Instant::now();
        assert!(matches!(proc.process_frame(&f, t0, &p), FrameOut::Send));
        // Same scene again: dithered codes may differ by 1, but nothing changed.
        for k in 1..=8u64 {
            let t = t0 + std::time::Duration::from_millis(16 * k);
            assert!(matches!(proc.process_frame(&f, t, &p), FrameOut::Skip), "frame {k} resent");
        }
        // A real change of more than the deadband is sent at once.
        let c2 = [0.40f32, 0.40, 0.40];
        let f2 = frame([c2, c2]);
        let t = t0 + std::time::Duration::from_millis(16 * 9);
        assert!(matches!(proc.process_frame(&f2, t, &p), FrameOut::Send));
    }

    #[test]
    fn big_jump_snaps_instead_of_smearing_scene_cut() {
        let mut proc = two_zone_processor();
        let p = params(
            Calibration::default(),
            ColorConfig::default(),
            SmoothingConfig { attack_ms: 500.0, release_ms: 500.0, snap_delta: 0.4, deadband: 0, dither: false },
        );
        let t0 = Instant::now();
        let black = frame([[0.0; 3], [0.0; 3]]);
        let white = frame([[1.0; 3], [1.0; 3]]);
        proc.process_frame(&black, t0, &p);
        proc.process_frame(&white, t0 + std::time::Duration::from_millis(16), &p);
        assert_eq!(proc.colors()[0], [255, 255, 255], "scene cut should snap to white");
    }

    #[test]
    fn dithering_spreads_a_fractional_drive_over_adjacent_codes() {
        // Direct test of the error diffusion rule used by the pipeline: a
        // drive value of 100.4 must alternate 100 and 101 so the long-run
        // average is 100.4 instead of a flat 100.
        let target = 100.4f32;
        let mut err = 0.0f32;
        let mut sum = 0i32;
        let mut seen = [false; 2];
        let n = 5000;
        for _ in 0..n {
            let v = target + err;
            let q = v.round().clamp(0.0, 255.0);
            err = (v - q).clamp(-1.0, 1.0);
            sum += q as i32;
            if q == 100.0 {
                seen[0] = true;
            }
            if q == 101.0 {
                seen[1] = true;
            }
        }
        let avg = sum as f32 / n as f32;
        assert!((avg - target).abs() < 0.01, "avg {avg}");
        assert!(seen[0] && seen[1], "both adjacent codes should appear");
    }

    #[test]
    fn dithering_is_off_when_disabled() {
        let mut proc = two_zone_processor();
        let p = neutral(); // dither false, deadband 0, no smoothing
        let f = frame([[0.3, 0.3, 0.3], [0.3, 0.3, 0.3]]);
        let t0 = Instant::now();
        proc.process_frame(&f, t0, &p);
        let first = proc.colors()[0];
        // Same input again: with no dither and deadband 0 nothing changes.
        let out = proc.process_frame(&f, t0 + std::time::Duration::from_millis(16), &p);
        assert!(matches!(out, FrameOut::Skip));
        assert_eq!(proc.colors()[0], first);
        assert_eq!(proc.err[0], [0.0; 3]);
    }

    #[test]
    fn immersion_boosts_saturation_and_slows_release() {
        let base = ColorConfig::default();
        let faithful = params(Calibration::default(), base.clone(), SmoothingConfig::default());
        let cinematic = params(
            Calibration::default(),
            ColorConfig { immersion: 1.0, ..base },
            SmoothingConfig::default(),
        );
        // Immersion 0 keeps the user's values exactly.
        assert!((faithful.saturation - 1.0).abs() < 1e-6);
        assert!((faithful.release_tau - 0.200).abs() < 1e-6);
        assert!((faithful.attack_tau - 0.060).abs() < 1e-6);
        // Immersion 1 adds saturation, slows release more than attack, deepens the toe.
        assert!((cinematic.saturation - 1.30).abs() < 1e-5);
        assert!((cinematic.release_tau - 0.320).abs() < 1e-5);
        assert!((cinematic.attack_tau - 0.072).abs() < 1e-5);
        assert!((cinematic.black_toe - 0.0135).abs() < 1e-5);
    }

    #[test]
    fn test_pattern_marks_each_side() {
        let pat = layout_test_pattern(6, 2, 2, 2);
        assert_eq!(pat[0], [255, 0, 0]);
        assert_eq!(pat[1], [255, 0, 0]);
        assert_eq!(pat[2], [0, 255, 0]);
        assert_eq!(pat[4], [0, 0, 255]);
        // Last LED is white so the strip end is visible.
        assert_eq!(pat[5], [255, 255, 255]);
        assert_eq!(pat.len(), 6);
    }
}
