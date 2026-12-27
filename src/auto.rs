//! Automatic setup: a full-screen colour test of the capture path, a speed
//! benchmark that picks the capture width and rate, and a black-screen check.
//!
//! The test uses the GlowSync window itself, made full screen on the chosen
//! monitor. It steps one piece at a time from the normal UI frame loop, so the
//! window keeps repainting and the app never blocks. Each known sRGB patch is
//! captured through the real DXGI capture path (the same code as screen
//! sync), the centre pixels are read, and the linear-light result is compared
//! with what the screen was asked to show. That catches a wrong monitor,
//! wrong HDR handling, gamma errors and a black screen that is not black.
//!
//! The benchmark then flips the screen between white and black as fast as the
//! display presents, at several downscale widths. It measures the real
//! capture rate and the CPU time per frame, so GlowSync can pick the widest
//! frame that still stays well inside one screen refresh.
//!
//! Software can only test the screen side. The LED side (which LED is on
//! which side, and the true-white tint on the wall) is checked by eye in the
//! Auto tab.

use std::time::{Duration, Instant};

use crate::capture::{CaptureError, DxgiCapturer, MonitorInfo};
use crate::config::{Config, HdrMode};
use crate::engine::Engine;
use crate::pipeline::{FrameProcessor, LinearFrame, PipelineParams, srgb8_linear};
use crate::sampling::ZoneMap;

/// Patches shown during the screen test. Black and the near-black grey come
/// first: they check that a black screen stays dark.
const PATCHES: [(&str, [u8; 3]); 9] = [
    ("Black", [0, 0, 0]),
    ("Near-black 16", [16, 16, 16]),
    ("Mid grey 128", [128, 128, 128]),
    ("White", [255, 255, 255]),
    ("Red", [255, 0, 0]),
    ("Green", [0, 255, 0]),
    ("Blue", [0, 0, 255]),
    ("Cyan", [0, 255, 255]),
    ("Yellow", [255, 255, 0]),
];

/// Frame widths tested by the speed benchmark.
const WIDTHS: [u32; 3] = [320, 480, 640];

/// How long a patch stays on screen before it is captured.
const PATCH_SETTLE: Duration = Duration::from_millis(110);
/// How long one width is benchmarked.
const BENCH_TIME: Duration = Duration::from_millis(600);
/// Highest capture rate auto picks, so USB can carry every frame.
const MAX_AUTO_FPS: u32 = 120;

/// One line of the auto report for the UI. `ok = false` draws it as a warning.
#[derive(Debug, Clone)]
pub struct ReportLine {
    pub text: String,
    pub ok: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AutoReport {
    pub lines: Vec<ReportLine>,
}

impl AutoReport {
    fn ok(&mut self, text: impl Into<String>) {
        self.lines.push(ReportLine { text: text.into(), ok: true });
    }
    fn warn(&mut self, text: impl Into<String>) {
        self.lines.push(ReportLine { text: text.into(), ok: false });
    }
}

/// Result for one shown patch.
#[derive(Debug, Clone)]
struct PatchStat {
    name: &'static str,
    expected: [f32; 3],
    got: [f32; 3],
    error: f32,
    ok: bool,
}

struct PatchTest {
    stats: Vec<PatchStat>,
    /// Sum of the errors on the neutral patches (near-black, grey, white).
    /// Used to decide whether the HDR handling needs a second try.
    neutral_error: f32,
}

/// Result of the speed benchmark at one frame width.
#[derive(Debug, Clone, Copy)]
pub struct WidthResult {
    pub width: u32,
    pub fps: f32,
    pub process_ms: f32,
    pub min_zone_px: usize,
}

/// Pick the capture width: the widest frame whose CPU time per frame is at
/// most 0.75 ms and whose smallest LED zone still has 16 pixels or more.
/// When no width reaches that, use the cheapest (narrowest) one.
fn pick_width(results: &[WidthResult]) -> Option<WidthResult> {
    results
        .iter()
        .filter(|r| r.process_ms <= 0.75 && r.min_zone_px >= 16)
        .max_by_key(|r| r.width)
        .or_else(|| results.iter().min_by_key(|r| r.width))
        .copied()
}

/// Error of one captured patch against the colour that was shown: the
/// largest per-channel difference in linear light.
fn patch_error(got: [f32; 3], expected: [f32; 3]) -> f32 {
    (0..3).map(|c| (got[c] - expected[c]).abs()).fold(0.0f32, f32::max)
}

fn patch_tolerance(rgb: [u8; 3]) -> f32 {
    if rgb == [0, 0, 0] { 0.02 } else { 0.06 }
}

/// Mean linear colour of the centre of the captured frame (away from screen
/// edges and corners, so the window border cannot affect it).
fn sample_center(frame: &LinearFrame) -> [f32; 3] {
    if frame.width == 0 || frame.height == 0 {
        return [0.0; 3];
    }
    let x0 = frame.width / 4;
    let x1 = (frame.width * 3 / 4).max(x0 + 1).min(frame.width);
    let y0 = frame.height * 3 / 8;
    let y1 = (frame.height * 5 / 8).max(y0 + 1).min(frame.height);
    let mut sum = [0.0f64; 3];
    let mut n = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * frame.width + x) * 4;
            for c in 0..3 {
                sum[c] += frame.data[i + c].max(0.0) as f64;
            }
            n += 1;
        }
    }
    let inv = 1.0 / n.max(1) as f64;
    [(sum[0] * inv) as f32, (sum[1] * inv) as f32, (sum[2] * inv) as f32]
}

/// Tint words for the guided white-balance check. Each one moves the three
/// white-balance gains the right way, a small step at a time.
pub fn nudge_white_balance(wb: &mut [f32; 3], too_blue: bool, too_green: bool, too_pink: bool, too_yellow: bool) {
    if too_blue {
        wb[2] *= 0.93;
        wb[0] *= 1.03;
    }
    if too_green {
        wb[1] *= 0.93;
        wb[0] *= 1.02;
        wb[2] *= 1.02;
    }
    if too_pink {
        wb[1] *= 1.07;
    }
    if too_yellow {
        wb[2] *= 1.08;
    }
    for v in wb.iter_mut() {
        *v = v.clamp(0.3, 2.0);
    }
}

fn fmt_rgb(c: [f32; 3]) -> String {
    format!("({:.3}, {:.3}, {:.3})", c[0], c[1], c[2])
}

enum State {
    /// Wait for the engine to release the desktop, and for the window to
    /// become full screen.
    WaitRelease { t0: Instant },
    StartPatches,
    Patch {
        cap: Box<DxgiCapturer>,
        index: usize,
        shown_at: Instant,
        give_up: Instant,
        stats: Vec<PatchStat>,
        neutral_error: f32,
    },
    StartBench { idx: usize },
    BenchSettle {
        cap: Box<DxgiCapturer>,
        idx: usize,
        shown_at: Instant,
        tried: u32,
    },
    Bench {
        cap: Box<DxgiCapturer>,
        idx: usize,
        proc: FrameProcessor,
        min_zone_px: usize,
        started: Instant,
        fresh: u32,
        process_s: f64,
        toggle: bool,
    },
    Done,
}

/// One automatic setup run in progress. The UI calls [`AutoRun::step`] once
/// per frame while it drives the full-screen test, and paints
/// [`AutoRun::colour`] over the whole window.
pub struct AutoRun {
    mon: MonitorInfo,
    colour: [u8; 3],
    width: u32,
    hdr: HdrMode,
    initial_hdr: HdrMode,
    first_test: Option<PatchTest>,
    patches: Option<PatchTest>,
    screen_failed: Option<String>,
    bench: Vec<WidthResult>,
    state: State,
    frame: LinearFrame,
}

impl AutoRun {
    pub fn start(mon: MonitorInfo, cfg: &Config) -> Self {
        Self {
            mon,
            colour: [0, 0, 0],
            width: cfg.capture.small_width.clamp(80, 960),
            hdr: cfg.capture.hdr,
            initial_hdr: cfg.capture.hdr,
            first_test: None,
            patches: None,
            screen_failed: None,
            bench: Vec::new(),
            state: State::WaitRelease { t0: Instant::now() },
            frame: LinearFrame::new(1, 1),
        }
    }

    /// Colour the window must show right now.
    pub fn colour(&self) -> [u8; 3] {
        self.colour
    }

    /// Advance one step. Returns the report when the run is finished.
    pub fn step(&mut self, engine: &Engine, cfg: &mut Config) -> Option<AutoReport> {
        let mut state = std::mem::replace(&mut self.state, State::Done);
        loop {
            match state {
                State::Done => return Some(self.finish(cfg)),
                State::WaitRelease { t0 } => {
                    let released = !engine.stats.capturer_active.load(std::sync::atomic::Ordering::Acquire);
                    // Give the window time to become full screen and settle.
                    if (released && t0.elapsed() >= Duration::from_millis(350)) || t0.elapsed() >= Duration::from_millis(1500) {
                        state = State::StartPatches;
                    } else {
                        self.state = State::WaitRelease { t0 };
                        return None;
                    }
                }
                State::StartPatches => match DxgiCapturer::new(self.mon.index, self.width, self.hdr) {
                    Ok(cap) => {
                        self.colour = PATCHES[0].1;
                        let now = Instant::now();
                        self.state = State::Patch {
                            cap: Box::new(cap),
                            index: 0,
                            shown_at: now,
                            give_up: now + Duration::from_millis(900),
                            stats: Vec::with_capacity(PATCHES.len()),
                            neutral_error: 0.0,
                        };
                        return None;
                    }
                    Err(e) => {
                        self.screen_failed = Some(format!("could not start the capture path ({e})"));
                        state = State::StartBench { idx: 0 };
                    }
                },
                State::Patch {
                    mut cap,
                    index,
                    shown_at,
                    give_up,
                    mut stats,
                    mut neutral_error,
                } => {
                    let rgb = PATCHES[index].1;
                    if shown_at.elapsed() < PATCH_SETTLE {
                        self.state = State::Patch { cap, index, shown_at, give_up, stats, neutral_error };
                        return None;
                    }
                    match cap.acquire(&mut self.frame) {
                        Ok(()) => {
                            let got = sample_center(&self.frame);
                            let expected = srgb8_linear(rgb);
                            let error = patch_error(got, expected);
                            let neutral = rgb[0] == rgb[1] && rgb[1] == rgb[2] && rgb[0] != 0;
                            if neutral {
                                neutral_error += error;
                            }
                            stats.push(PatchStat {
                                name: PATCHES[index].0,
                                expected,
                                got,
                                error,
                                ok: error <= patch_tolerance(rgb),
                            });
                            let next = index + 1;
                            if next < PATCHES.len() {
                                self.colour = PATCHES[next].1;
                                let now = Instant::now();
                                self.state = State::Patch {
                                    cap,
                                    index: next,
                                    shown_at: now,
                                    give_up: now + Duration::from_millis(900),
                                    stats,
                                    neutral_error,
                                };
                                return None;
                            }
                            let test = PatchTest { stats, neutral_error };
                            // HDR auto: if the neutral patches came out far
                            // from what was shown on an HDR desktop, try
                            // plain sRGB handling and keep whichever is closer.
                            if self.initial_hdr == HdrMode::Auto {
                                if self.first_test.is_none() && test.neutral_error > 0.18 {
                                    self.first_test = Some(test);
                                    self.hdr = HdrMode::Off;
                                    state = State::StartPatches;
                                    continue;
                                }
                                if let Some(first) = self.first_test.take() {
                                    if test.neutral_error + 0.03 < first.neutral_error {
                                        self.patches = Some(test);
                                    } else {
                                        self.hdr = HdrMode::Auto;
                                        self.patches = Some(first);
                                    }
                                    state = State::StartBench { idx: 0 };
                                    continue;
                                }
                            }
                            self.patches = Some(test);
                            state = State::StartBench { idx: 0 };
                        }
                        Err(CaptureError::Timeout) => {
                            if Instant::now() >= give_up {
                                self.screen_failed = Some("no desktop frame arrived during the test".into());
                                state = State::StartBench { idx: 0 };
                            } else {
                                self.state = State::Patch { cap, index, shown_at, give_up, stats, neutral_error };
                                return None;
                            }
                        }
                        Err(e) => {
                            self.screen_failed = Some(format!("capture error ({e})"));
                            state = State::StartBench { idx: 0 };
                        }
                    }
                }
                State::StartBench { idx } => {
                    if idx >= WIDTHS.len() {
                        self.state = State::Done;
                        return Some(self.finish(cfg));
                    }
                    let w = WIDTHS[idx];
                    match DxgiCapturer::new(self.mon.index, w, self.hdr) {
                        Ok(cap) => {
                            self.colour = [255, 255, 255];
                            self.state = State::BenchSettle {
                                cap: Box::new(cap),
                                idx,
                                shown_at: Instant::now(),
                                tried: 0,
                            };
                            return None;
                        }
                        Err(_) => state = State::StartBench { idx: idx + 1 },
                    }
                }
                State::BenchSettle { mut cap, idx, shown_at, tried } => {
                    let width = WIDTHS[idx];
                    if shown_at.elapsed() < Duration::from_millis(120) {
                        self.state = State::BenchSettle { cap, idx, shown_at, tried };
                        return None;
                    }
                    match cap.acquire(&mut self.frame) {
                        Ok(()) => match ZoneMap::build(&cfg.layout, cfg.layout.total(), self.frame.width, self.frame.height) {
                            Ok(zones) => {
                                let min_zone_px = zones.rects.iter().map(|r| r.area()).min().unwrap_or(0);
                                self.state = State::Bench {
                                    cap,
                                    idx,
                                    proc: FrameProcessor::new(zones),
                                    min_zone_px,
                                    started: Instant::now(),
                                    fresh: 0,
                                    process_s: 0.0,
                                    toggle: false,
                                };
                                return None;
                            }
                            Err(_) => state = State::StartBench { idx: idx + 1 },
                        },
                        Err(CaptureError::Timeout) => {
                            if tried >= 12 || shown_at.elapsed() > Duration::from_millis(800) {
                                state = State::StartBench { idx: idx + 1 };
                            } else {
                                self.state = State::BenchSettle { cap, idx, shown_at, tried: tried + 1 };
                                return None;
                            }
                        }
                        Err(_) => {
                            let _ = width;
                            state = State::StartBench { idx: idx + 1 };
                        }
                    }
                }
                State::Bench {
                    mut cap,
                    idx,
                    mut proc,
                    min_zone_px,
                    started,
                    mut fresh,
                    mut process_s,
                    mut toggle,
                } => {
                    let width = WIDTHS[idx];
                    if started.elapsed() >= BENCH_TIME {
                        let elapsed = started.elapsed().as_secs_f32().max(1e-3);
                        let fps = fresh as f32 / elapsed;
                        let process_ms = if fresh > 0 { (process_s / fresh as f64 * 1000.0) as f32 } else { 999.0 };
                        self.bench.push(WidthResult { width, fps, process_ms, min_zone_px });
                        state = State::StartBench { idx: idx + 1 };
                        continue;
                    }
                    toggle = !toggle;
                    self.colour = if toggle { [255, 255, 255] } else { [0, 0, 0] };
                    match cap.acquire(&mut self.frame) {
                        Ok(()) => {
                            fresh += 1;
                            let t0 = Instant::now();
                            let params = PipelineParams::from_config(cfg);
                            let _ = proc.process_frame(&self.frame, t0, &params);
                            process_s += t0.elapsed().as_secs_f64();
                        }
                        Err(CaptureError::Timeout) => {}
                        Err(_) => {
                            self.bench.push(WidthResult { width, fps: 0.0, process_ms: 999.0, min_zone_px });
                            self.state = State::StartBench { idx: idx + 1 };
                            return None;
                        }
                    }
                    self.state = State::Bench {
                        cap,
                        idx,
                        proc,
                        min_zone_px,
                        started,
                        fresh,
                        process_s,
                        toggle,
                    };
                    return None;
                }
            }
        }
    }

    /// Apply the measured settings to `cfg` and build the report.
    fn finish(&mut self, cfg: &mut Config) -> AutoReport {
        let mut report = AutoReport::default();
        match (&self.screen_failed, &self.patches) {
            (Some(why), _) => report.warn(format!(
                "Screen test failed: {why}. Keeping the current frame width and capture rate."
            )),
            (None, None) => report.warn("Screen test failed: no frame could be captured."),
            (None, Some(test)) => {
                let bad: Vec<&PatchStat> = test.stats.iter().filter(|s| !s.ok).collect();
                if bad.is_empty() {
                    report.ok(format!(
                        "Colour check passed: all {} test patches match the screen.",
                        test.stats.len()
                    ));
                } else {
                    report.warn(format!(
                        "Colour check: {} of {} test patches do not match the screen.",
                        bad.len(),
                        test.stats.len()
                    ));
                    for s in &bad {
                        report.warn(format!(
                            "  {}: screen linear {} but capture got {} (off by {:.3}).",
                            s.name,
                            fmt_rgb(s.expected),
                            fmt_rgb(s.got),
                            s.error
                        ));
                    }
                }
                if let Some(black) = test.stats.first() {
                    let leak = black.got[0].max(black.got[1]).max(black.got[2]);
                    if leak <= 0.002 {
                        report.ok("Black screen: the capture reads pure black, so the LEDs stay off.");
                    } else {
                        let needed = (leak * 3.5).clamp(0.0, 0.03);
                        if needed > cfg.color.black_toe + 0.0005 {
                            cfg.color.black_toe = needed;
                            report.ok(format!(
                                "Black screen leak ({leak:.3} linear) fixed: near-black cutoff raised to {needed:.3}."
                            ));
                        } else {
                            report.warn(format!(
                                "Black screen leak ({leak:.3} linear); the near-black cutoff is already {:.3}.",
                                cfg.color.black_toe
                            ));
                        }
                    }
                }
            }
        }

        if self.screen_failed.is_none() && self.patches.is_some() {
            cfg.capture.hdr = self.hdr;
        }

        if self.bench.is_empty() {
            if self.screen_failed.is_none() && self.patches.is_some() {
                report.warn("Speed test failed: keeping the current frame width and capture rate.");
            }
        } else {
            for r in &self.bench {
                report.ok(format!(
                    "Width {} px: {:.0} fps, {:.2} ms per frame, smallest LED zone {} px.",
                    r.width, r.fps, r.process_ms, r.min_zone_px
                ));
            }
            if let Some(chosen) = pick_width(&self.bench) {
                let mut fps = if (20.0..=240.0).contains(&chosen.fps) {
                    chosen.fps.round() as u32
                } else {
                    cfg.capture.fps
                };
                // A 66-LED frame needs about 6 ms of USB time. Cap the capture
                // rate at 120 fps so the sender keeps up even on a busy,
                // full-colour screen (no growing latency, no dropped frames).
                let capped = fps > MAX_AUTO_FPS;
                fps = fps.min(MAX_AUTO_FPS);
                cfg.capture.small_width = chosen.width.clamp(80, 960);
                cfg.capture.fps = fps.clamp(1, 240);
                let hdr_text = match cfg.capture.hdr {
                    HdrMode::Auto => "auto",
                    HdrMode::Off => "off",
                };
                if capped {
                    report.ok(format!(
                        "Applied: {} px wide frame, {} fps capture (screen runs at {:.0} fps; capped for USB headroom), HDR {}.",
                        cfg.capture.small_width, cfg.capture.fps, chosen.fps, hdr_text
                    ));
                } else {
                    report.ok(format!(
                        "Applied: {} px wide frame, {} fps capture, HDR {}.",
                        cfg.capture.small_width, cfg.capture.fps, hdr_text
                    ));
                }
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wr(width: u32, process_ms: f32, min_zone_px: usize) -> WidthResult {
        WidthResult { width, fps: 60.0, process_ms, min_zone_px }
    }

    #[test]
    fn patch_error_is_the_largest_channel_difference() {
        assert!((patch_error([1.0, 0.0, 0.0], [1.0, 0.0, 0.0]) - 0.0).abs() < 1e-6);
        assert!((patch_error([0.9, 0.5, 0.0], [1.0, 0.5, 0.0]) - 0.1).abs() < 1e-6);
        assert!((patch_error([0.2, 0.2, 0.2], [0.0, 0.0, 0.0]) - 0.2).abs() < 1e-6);
    }

    #[test]
    fn pick_width_takes_the_widest_fast_enough_frame() {
        let cheap_fast = [wr(320, 0.10, 180), wr(480, 0.20, 300), wr(640, 0.40, 600)];
        assert_eq!(pick_width(&cheap_fast).unwrap().width, 640);
        // 640 is too slow for the budget: 480 wins.
        let slow_big = [wr(320, 0.10, 180), wr(480, 0.30, 300), wr(640, 1.20, 600)];
        assert_eq!(pick_width(&slow_big).unwrap().width, 480);
        // Tiny zones (fewer than 16 px) are not good enough, however fast.
        let tiny = [wr(320, 0.10, 180), wr(480, 0.20, 8), wr(640, 1.50, 4)];
        assert_eq!(pick_width(&tiny).unwrap().width, 320);
        // Nothing meets the budget: the narrowest frame.
        let all_slow = [wr(320, 1.0, 180), wr(480, 2.0, 300)];
        assert_eq!(pick_width(&all_slow).unwrap().width, 320);
        assert!(pick_width(&[]).is_none());
    }

    #[test]
    fn white_balance_nudges_move_in_the_right_direction() {
        // Light looks too blue: cut blue, lift red a little.
        let mut wb = [1.0f32, 1.0, 1.0];
        nudge_white_balance(&mut wb, true, false, false, false);
        assert!(wb[2] < 1.0 && wb[0] > 1.0 && (wb[1] - 1.0).abs() < 1e-6);
        // Light looks too green: cut green.
        let mut wb = [1.0f32, 1.0, 1.0];
        nudge_white_balance(&mut wb, false, true, false, false);
        assert!(wb[1] < 1.0);
        // Light looks too pink: add green. Too yellow: add blue.
        let mut wb = [1.0f32, 1.0, 1.0];
        nudge_white_balance(&mut wb, false, false, true, false);
        assert!(wb[1] > 1.0 && wb[0] == 1.0 && wb[2] == 1.0);
        let mut wb = [1.0f32, 1.0, 1.0];
        nudge_white_balance(&mut wb, false, false, false, true);
        assert!(wb[2] > 1.0 && wb[0] == 1.0 && wb[1] == 1.0);
        // Gains stay inside the safe range.
        let mut wb = [0.31f32, 1.99, 1.99];
        for _ in 0..50 {
            nudge_white_balance(&mut wb, true, false, false, true);
        }
        assert!(wb.iter().all(|v| (0.3..=2.0).contains(v)), "{wb:?}");
    }
}
