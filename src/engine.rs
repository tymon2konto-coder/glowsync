//! Engine: three cooperating parts on separate threads.
//!
//! * **capture thread** – owns the DXGI capturer and the frame processor. It
//!   waits for a new desktop frame, runs the colour pipeline and publishes the
//!   newest LED colours into a one-slot mailbox (newest frame wins, no queue).
//! * **sender thread** – owns the HID handle. It takes the newest frame from
//!   the mailbox, encodes it as `SC`/`RB` frames and writes it to the strip.
//!   On write errors, unplug or missing device it closes the handle and
//!   reopens it once per second.
//! * **UI thread** – reads and changes shared state; it never touches the
//!   device or the capture objects.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use arc_swap::ArcSwap;
use hidapi::HidApi;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::capture::{CaptureError, DxgiCapturer};
use crate::config::Config;
use crate::device::{self, DeviceHandle};
use crate::pipeline::{FrameOut, FrameProcessor, LinearFrame, PipelineParams, layout_test_pattern, srgb8_linear};
use crate::sampling::{LayoutConfig, PixelRect, ZoneMap};

/// What the strip should show right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputMode {
    /// Ambient lighting that follows the screen.
    Sync,
    /// One fixed colour, in screen sRGB (goes through calibration and smoothing).
    Static([u8; 3]),
    /// All LEDs off.
    Off,
}

impl Default for OutputMode {
    fn default() -> Self {
        OutputMode::Sync
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Control {
    pub output: OutputMode,
    /// Show the layout test pattern instead of the screen colours.
    pub test_pattern: bool,
    /// Freeze the output; the strip keeps its last frame.
    pub paused: bool,
}

/// Compiled configuration snapshot, replaced as a whole on every change.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub generation: u64,
    pub params: PipelineParams,
    pub cfg: Config,
}

/// One frame on its way to the strip.
#[derive(Debug, Clone)]
pub struct SlotFrame {
    pub payload: FramePayload,
    /// When the frame was ready (acquisition finished, or the static tick).
    pub ready_at: Instant,
    pub seq: u64,
}

#[derive(Debug, Clone)]
pub enum FramePayload {
    /// Per-LED colours, one entry per LED (LED 1 first).
    Colors(Vec<[u8; 3]>),
    /// One colour for the whole strip: sent as one range record (1 report).
    Solid([u8; 3]),
}

/// One-slot mailbox: a new frame replaces an older unsent one.
pub struct LatestSlot {
    state: Mutex<SlotState>,
    cv: Condvar,
}

struct SlotState {
    frame: Option<SlotFrame>,
    closed: bool,
}

impl LatestSlot {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState { frame: None, closed: false }),
            cv: Condvar::new(),
        }
    }

    /// Store a frame. Returns the number of older unsent frames it replaced (0 or 1).
    fn publish(&self, frame: SlotFrame) -> usize {
        let mut st = self.state.lock().unwrap();
        let replaced = usize::from(st.frame.is_some());
        st.frame = Some(frame);
        self.cv.notify_one();
        replaced
    }

    /// Wait up to `timeout` for a frame. Returns None on timeout or when woken.
    fn take(&self, timeout: Duration) -> Option<SlotFrame> {
        let deadline = Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(f) = st.frame.take() {
                return Some(f);
            }
            if st.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self.cv.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
    }

    /// Wake every waiter and make further takes return at once (shutdown).
    fn close(&self) {
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        self.cv.notify_all();
    }
}

/// Live statistics for the UI and logs. All fields are atomics: any thread
/// may write them without blocking the hot path.
#[derive(Default)]
pub struct Stats {
    pub connected: AtomicBool,
    /// True while the capture thread holds the desktop duplication (the Auto
    /// screen test waits for this to go false before it captures itself).
    pub capturer_active: AtomicBool,
    /// LED count reported by the device (0 = not known yet).
    pub led_count: AtomicU16,
    /// Firmware packed as major << 16 | minor << 8 | patch.
    pub firmware: AtomicU32,
    /// Controller brightness register last written.
    pub brightness_reg: AtomicU32,
    /// Capture rate, milli-frames per second.
    pub captured_fps: AtomicU32,
    /// USB send rate, milli-frames per second.
    pub sent_fps: AtomicU32,
    /// Average time from "frame ready" to "USB write finished", microseconds.
    pub latency_us: AtomicU32,
    /// Last frame latency, microseconds.
    pub latency_last_us: AtomicU32,
    /// Average age of the desktop image when we acquired it (present -> acquire), microseconds.
    pub frame_age_us: AtomicU32,
    /// Average USB write time per frame (encoding + HID writes), microseconds.
    pub write_us: AtomicU32,
    /// Average CPU time for one capture + colour pipeline pass, microseconds.
    pub process_us: AtomicU32,
    pub frames_captured: AtomicU64,
    pub frames_sent: AtomicU64,
    /// Frames the pipeline decided not to send (deadband / no change).
    pub frames_skipped: AtomicU64,
    /// Frames replaced in the mailbox before the sender took them.
    pub frames_dropped: AtomicU64,
    pub device_opens: AtomicU64,
    pub last_error: Mutex<Option<String>>,
}

pub struct Engine {
    runtime: ArcSwap<Runtime>,
    control: Mutex<Control>,
    slot: Arc<LatestSlot>,
    pub stats: Arc<Stats>,
    shutdown: AtomicBool,
    config_path: PathBuf,
    config: Mutex<Config>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Engine {
    /// Create the engine and start the capture and sender threads.
    pub fn start(mut cfg: Config, config_path: PathBuf) -> Result<Arc<Engine>> {
        cfg.sanitize();
        let runtime = Runtime {
            generation: 1,
            params: PipelineParams::from_config(&cfg),
            cfg: cfg.clone(),
        };
        let engine = Arc::new(Engine {
            runtime: ArcSwap::from_pointee(runtime),
            control: Mutex::new(Control::default()),
            slot: Arc::new(LatestSlot::new()),
            stats: Arc::new(Stats::default()),
            shutdown: AtomicBool::new(false),
            config_path,
            config: Mutex::new(cfg),
            workers: Mutex::new(Vec::new()),
        });
        let mut workers = Vec::new();
        {
            let e = engine.clone();
            workers.push(
                std::thread::Builder::new()
                    .name("glowsync-capture".into())
                    .spawn(move || capture_loop(e))?,
            );
        }
        {
            let e = engine.clone();
            workers.push(
                std::thread::Builder::new()
                    .name("glowsync-sender".into())
                    .spawn(move || sender_loop(e))?,
            );
        }
        *engine.workers.lock().unwrap() = workers;
        Ok(engine)
    }

    pub fn runtime(&self) -> Arc<Runtime> {
        self.runtime.load_full()
    }

    pub fn config(&self) -> Config {
        self.config.lock().unwrap().clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// Sanitize `cfg`, apply it live if it changed and return the sanitized
    /// config (the caller should store the returned value as its draft).
    pub fn set_config(&self, mut cfg: Config) -> Config {
        cfg.sanitize();
        let prev = self.runtime.load();
        if prev.cfg != cfg {
            let generation = prev.generation + 1;
            let runtime = Runtime {
                generation,
                params: PipelineParams::from_config(&cfg),
                cfg: cfg.clone(),
            };
            self.runtime.store(Arc::new(runtime));
            *self.config.lock().unwrap() = cfg.clone();
        }
        cfg
    }

    /// Write the last applied config to disk.
    pub fn save_config(&self) -> Result<()> {
        self.config.lock().unwrap().save(&self.config_path)
    }

    /// Re-read the config file from disk and apply it. On a parse error the
    /// current config stays active and the error is returned.
    pub fn reload_config(&self) -> Result<Config> {
        let text = std::fs::read_to_string(&self.config_path)?;
        let cfg = Config::from_toml(&text)?;
        Ok(self.set_config(cfg))
    }

    pub fn control(&self) -> Control {
        *self.control.lock().unwrap()
    }

    pub fn set_control(&self, control: Control) {
        *self.control.lock().unwrap() = control;
    }

    pub fn update_control(&self, f: impl FnOnce(&mut Control)) {
        let mut c = self.control.lock().unwrap();
        f(&mut c);
    }

    fn set_error(&self, msg: String) {
        let mut slot = self.stats.last_error.lock().unwrap();
        if slot.as_deref() != Some(msg.as_str()) {
            warn!("{msg}");
            *slot = Some(msg);
        }
    }

    fn clear_error(&self) {
        let mut slot = self.stats.last_error.lock().unwrap();
        if slot.is_some() {
            *slot = None;
        }
    }

    /// Stop both threads and wait for them. The sender writes a black frame
    /// before it exits.
    pub fn stop(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        self.slot.close();
        let workers = std::mem::take(&mut *self.workers.lock().unwrap());
        for w in workers {
            let _ = w.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn ewma(prev: u32, sample: u32) -> u32 {
    if prev == 0 {
        sample
    } else {
        ((prev as u64 * 7 + sample as u64) / 8) as u32
    }
}

struct FpsMeter {
    count: u32,
    start: Instant,
}

impl FpsMeter {
    fn new() -> Self {
        Self {
            count: 0,
            start: Instant::now(),
        }
    }
    fn tick(&mut self, now: Instant) -> Option<f32> {
        self.count += 1;
        let el = now.saturating_duration_since(self.start);
        if el >= Duration::from_millis(500) {
            let fps = self.count as f32 / el.as_secs_f32();
            self.count = 0;
            self.start = now;
            Some(fps)
        } else {
            None
        }
    }
}

#[derive(Clone, PartialEq)]
enum ProcessorKey {
    Zones { layout: LayoutConfig, led_count: u16, w: usize, h: usize },
    Solid { led_count: u16 },
}

fn dummy_zones(led_count: u16) -> ZoneMap {
    ZoneMap {
        rects: vec![PixelRect { x0: 0, y0: 0, x1: 1, y1: 1 }; led_count as usize],
        width: 1,
        height: 1,
    }
}

fn layout_signature(layout: &LayoutConfig, led_count: u16) -> u64 {
    let mut h: u64 = led_count as u64;
    for v in [
        layout.left as u64,
        layout.top as u64,
        layout.right as u64,
        layout.bottom as u64,
        layout.start as u64,
        layout.direction as u64,
        (layout.depth * 1000.0) as u64,
        (layout.inset * 1000.0) as u64,
    ] {
        h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(v.wrapping_add(1));
    }
    h
}

fn capture_loop(engine: Arc<Engine>) {
    let mut capturer: Option<DxgiCapturer> = None;
    let mut capturer_key: Option<(u32, u32, crate::config::HdrMode)> = None;
    let mut processor: Option<FrameProcessor> = None;
    let mut processor_key: Option<ProcessorKey> = None;
    let mut have_frame = false;
    let mut frame = LinearFrame::new(1, 1);
    let mut one_shot: Option<(OutputMode, u64)> = None;
    let mut next_due = Instant::now();
    let mut capture_meter = FpsMeter::new();
    let mut seq: u64 = 0;

    while !engine.shutdown.load(Ordering::Relaxed) {
        let rt = engine.runtime.load_full();
        let ctl = engine.control();
        let led_count = engine.stats.led_count.load(Ordering::Acquire);

        // Wait until the device is known and the output is not paused.
        if ctl.paused || led_count == 0 || led_count > 253 {
            // Release the desktop duplication while paused or unplugged, so
            // the Auto screen test (or another app) can capture the desktop.
            if capturer.take().is_some() {
                capturer_key = None;
                have_frame = false;
            }
            engine.stats.capturer_active.store(false, Ordering::Release);
            std::thread::sleep(Duration::from_millis(10));
            if let Some(p) = processor.as_mut() {
                p.reset();
            }
            one_shot = None;
            continue;
        }

        let sync_capture = ctl.output == OutputMode::Sync && !ctl.test_pattern;
        if sync_capture {
            one_shot = None;

            // (Re)create the capturer when capture settings change or after an error.
            let key = (rt.cfg.capture.monitor, rt.cfg.capture.small_width, rt.cfg.capture.hdr);
            if capturer_key != Some(key) {
                capturer = None;
                capturer_key = None;
                match DxgiCapturer::new(key.0, key.1, key.2) {
                    Ok(c) => {
                        info!(
                            "capture: monitor #{} {}x{} {}, base SDR white {:.0} nits",
                            key.0, c.source_w, c.source_h, if key.2 == crate::config::HdrMode::Auto { "HDR auto" } else { "HDR off" }, c.sdr_white_nits
                        );
                        capturer = Some(c);
                        capturer_key = Some(key);
                        have_frame = false;
                        engine.stats.capturer_active.store(true, Ordering::Release);
                        engine.clear_error();
                    }
                    Err(e) => {
                        engine.set_error(format!("Capture: {e}"));
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }

            // Frame rate limit: at most capture.fps publishes per second.
            let min_interval = Duration::from_secs_f64(1.0 / rt.cfg.capture.fps.clamp(1, 240) as f64);
            let now = Instant::now();
            if next_due > now {
                std::thread::sleep((next_due - now).min(Duration::from_millis(8)));
                continue;
            }

            let fresh = match capturer.as_mut().unwrap().acquire(&mut frame) {
                Ok(()) => true,
                Err(CaptureError::Timeout) => {
                    // No new desktop image (static screen or a video held on a
                    // frame). Keep easing the last sampled colours toward the
                    // target, so fades stay smooth between desktop frames.
                    if !have_frame || processor.is_none() {
                        continue;
                    }
                    false
                }
                Err(CaptureError::AccessLost) => {
                    // Display mode change, lock screen or GPU reset: start over.
                    capturer = None;
                    capturer_key = None;
                    have_frame = false;
                    engine.stats.capturer_active.store(false, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(150));
                    continue;
                }
                Err(CaptureError::Other(m)) => {
                    capturer = None;
                    capturer_key = None;
                    have_frame = false;
                    engine.stats.capturer_active.store(false, Ordering::Release);
                    engine.set_error(format!("Capture: {m}"));
                    std::thread::sleep(Duration::from_millis(300));
                    continue;
                }
            };
            let acquired_at = Instant::now();
            next_due = acquired_at + min_interval;

            if fresh {
                have_frame = true;
                // Age of the desktop image: present time -> acquire time (QPC, 100 ns ticks).
                let c = capturer.as_ref().unwrap();
                if c.last_present_time > 0 && c.last_acquire_qpc > c.last_present_time {
                    let age_us = ((c.last_acquire_qpc - c.last_present_time) / 10).clamp(0, 1_000_000) as u32;
                    let prev = engine.stats.frame_age_us.load(Ordering::Relaxed);
                    engine.stats.frame_age_us.store(ewma(prev, age_us), Ordering::Relaxed);
                }
            }

            let pkey = ProcessorKey::Zones {
                layout: rt.cfg.layout.clone(),
                led_count,
                w: frame.width,
                h: frame.height,
            };
            if processor_key.as_ref() != Some(&pkey) {
                match ZoneMap::build(&rt.cfg.layout, led_count, frame.width, frame.height) {
                    Ok(zones) => {
                        processor = Some(FrameProcessor::new(zones));
                        processor_key = Some(pkey);
                        engine.clear_error();
                    }
                    Err(e) => {
                        engine.set_error(format!("Layout: {e}"));
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                }
            }

            let proc = processor.as_mut().unwrap();
            let t0 = Instant::now();
            let outcome = proc.process_frame(&frame, acquired_at, &rt.params);
            let process_us = t0.elapsed().as_micros().clamp(0, 1_000_000) as u32;
            let prev = engine.stats.process_us.load(Ordering::Relaxed);
            engine.stats.process_us.store(ewma(prev, process_us), Ordering::Relaxed);
            if fresh {
                engine.stats.frames_captured.fetch_add(1, Ordering::Relaxed);
                if let Some(fps) = capture_meter.tick(acquired_at) {
                    engine.stats.captured_fps.store((fps * 1000.0) as u32, Ordering::Relaxed);
                }
            }
            publish_outcome(&engine, proc, outcome, acquired_at, &mut seq);
        } else {
            // Non-capture modes run at about 60 Hz so smoothing, live slider
            // changes and mode switches take effect quickly. Release the
            // desktop duplication while no screen capture is needed.
            if capturer.take().is_some() {
                capturer_key = None;
                have_frame = false;
            }
            engine.stats.capturer_active.store(false, Ordering::Release);
            std::thread::sleep(Duration::from_millis(15));
            let now = Instant::now();
            match ctl.output {
                OutputMode::Off => {
                    let sig = (OutputMode::Off, 0);
                    if one_shot != Some(sig) {
                        seq += 1;
                        if engine.slot.publish(SlotFrame {
                            payload: FramePayload::Solid([0, 0, 0]),
                            ready_at: now,
                            seq,
                        }) == 1
                        {
                            engine.stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        one_shot = Some(sig);
                    }
                }
                OutputMode::Sync => {
                    // Layout test pattern: left red, top green, right blue, bottom yellow, last LED white.
                    let layout = &rt.cfg.layout;
                    let sig = (OutputMode::Sync, layout_signature(layout, led_count));
                    if one_shot != Some(sig) {
                        if layout.total() == led_count {
                            let pattern = layout_test_pattern(led_count, layout.left, layout.top, layout.right);
                            seq += 1;
                            if engine.slot.publish(SlotFrame {
                                payload: FramePayload::Colors(pattern),
                                ready_at: now,
                                seq,
                            }) == 1
                            {
                                engine.stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            one_shot = Some(sig);
                            engine.clear_error();
                        } else {
                            engine.set_error(format!(
                                "Layout: {} LEDs configured but the strip reports {led_count}",
                                layout.total()
                            ));
                        }
                    }
                }
                OutputMode::Static(color) => {
                    let pkey = ProcessorKey::Solid { led_count };
                    if processor_key.as_ref() != Some(&pkey) {
                        processor = Some(FrameProcessor::new(dummy_zones(led_count)));
                        processor_key = Some(pkey);
                    }
                    let proc = processor.as_mut().unwrap();
                    match proc.process_solid(srgb8_linear(color), now, &rt.params) {
                        FrameOut::Send => {
                            seq += 1;
                            if engine.slot.publish(SlotFrame {
                                payload: FramePayload::Colors(proc.colors().to_vec()),
                                ready_at: now,
                                seq,
                            }) == 1
                            {
                                engine.stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        FrameOut::Skip => {
                            engine.stats.frames_skipped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }
    info!("capture thread stopped");
}

/// Publish a pipeline result from the capture path: send colours to the
/// mailbox, or count the frame as skipped.
fn publish_outcome(engine: &Engine, proc: &FrameProcessor, outcome: FrameOut, ready_at: Instant, seq: &mut u64) {
    match outcome {
        FrameOut::Send => {
            *seq += 1;
            if engine.slot.publish(SlotFrame {
                payload: FramePayload::Colors(proc.colors().to_vec()),
                ready_at,
                seq: *seq,
            }) == 1
            {
                engine.stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        FrameOut::Skip => {
            engine.stats.frames_skipped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn open_device(api: &mut HidApi) -> Result<DeviceHandle> {
    api.refresh_devices().ok();
    let devices = device::enumerate(api);
    let chosen = device::pick_lighting_interface(&devices)
        .ok_or_else(|| anyhow::anyhow!("Robobloq controller (1A86:FE07, usage page 0xFF00) not found"))?;
    DeviceHandle::open(api, chosen)
}

fn sender_loop(engine: Arc<Engine>) {
    let mut api = match HidApi::new() {
        Ok(a) => a,
        Err(e) => {
            engine.set_error(format!("HID init failed: {e}"));
            return;
        }
    };
    let mut handle: Option<DeviceHandle> = None;
    let mut device_cfg = crate::config::DeviceConfig::default();
    let mut led_count: u16 = 0;
    let mut last_try = Instant::now() - Duration::from_secs(5);
    let mut send_meter = FpsMeter::new();

    while !engine.shutdown.load(Ordering::Relaxed) {
        // ---- no device yet: try to open one, at most once per second ----
        if handle.is_none() {
            if last_try.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            last_try = Instant::now();
            engine.stats.connected.store(false, Ordering::Relaxed);
            match open_device(&mut api) {
                Ok(mut h) => {
                    let rt = engine.runtime.load_full();
                    h.set_inter_report_delay(Duration::from_micros(rt.cfg.device.inter_report_delay_us));
                    // Stop any built-in effect, set the brightness register and read the strip size.
                    let _ = h.stop_effect();
                    let _ = h.set_brightness(rt.cfg.device.hardware_brightness);
                    match h.query_device_info() {
                        Ok(info) => {
                            let count = info.led_count.clamp(1, 253);
                            led_count = count;
                            let fw = ((info.firmware.0 as u32) << 16) | ((info.firmware.1 as u32) << 8) | info.firmware.2 as u32;
                            engine.stats.led_count.store(count, Ordering::Release);
                            engine.stats.firmware.store(fw, Ordering::Relaxed);
                            engine.stats.brightness_reg.store(rt.cfg.device.hardware_brightness as u32, Ordering::Relaxed);
                            engine.stats.connected.store(true, Ordering::Release);
                            engine.stats.device_opens.fetch_add(1, Ordering::Relaxed);
                            device_cfg = rt.cfg.device.clone();
                            info!(
                                "device: {} LEDs, firmware {}.{}.{}, brightness register {}",
                                count, info.firmware.0, info.firmware.1, info.firmware.2, rt.cfg.device.hardware_brightness
                            );
                            engine.clear_error();
                            handle = Some(h);
                            send_meter = FpsMeter::new();
                        }
                        Err(e) => {
                            engine.set_error(format!("Device: device info query failed: {e}"));
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                    }
                }
                Err(e) => {
                    engine.set_error(format!("Device: {e}"));
                    continue;
                }
            }
        }

        // ---- device open: wait for the next frame ----
        let Some(frame) = engine.slot.take(Duration::from_millis(50)) else {
            // No frame right now (static output settled, paused or idle):
            // still apply device setting changes made in the UI.
            let rt = engine.runtime.load_full();
            if let Some(h) = handle.as_mut() {
                if rt.cfg.device != device_cfg {
                    h.set_inter_report_delay(Duration::from_micros(rt.cfg.device.inter_report_delay_us));
                    if rt.cfg.device.hardware_brightness != device_cfg.hardware_brightness {
                        if let Err(e) = h.set_brightness(rt.cfg.device.hardware_brightness) {
                            engine.set_error(format!("USB write failed: {e}"));
                            handle = None;
                            led_count = 0;
                            engine.stats.led_count.store(0, Ordering::Release);
                            engine.stats.connected.store(false, Ordering::Release);
                            continue;
                        }
                        engine.stats.brightness_reg.store(rt.cfg.device.hardware_brightness as u32, Ordering::Relaxed);
                    }
                    device_cfg = rt.cfg.device.clone();
                }
            }
            continue;
        };

        let rt = engine.runtime.load_full();
        let Some(h) = handle.as_mut() else { continue };

        // Apply device settings that arrived with this frame.
        if rt.cfg.device != device_cfg {
            h.set_inter_report_delay(Duration::from_micros(rt.cfg.device.inter_report_delay_us));
            if rt.cfg.device.hardware_brightness != device_cfg.hardware_brightness {
                let _ = h.set_brightness(rt.cfg.device.hardware_brightness);
                engine.stats.brightness_reg.store(rt.cfg.device.hardware_brightness as u32, Ordering::Relaxed);
            }
            device_cfg = rt.cfg.device.clone();
        }

        let t0 = Instant::now();
        let result = match &frame.payload {
            FramePayload::Colors(colors) => {
                if colors.len() as u16 == led_count {
                    h.send_colors(colors, rt.params.merge_ranges, led_count).map(|_| ())
                } else {
                    // Layout was just changed; the capture thread will rebuild. Skip this frame.
                    Ok(())
                }
            }
            FramePayload::Solid(c) => h.send_solid(*c, led_count).map(|_| ()),
        };
        let write_us = t0.elapsed().as_micros().clamp(0, 1_000_000) as u32;
        match result {
            Ok(()) => {
                let done = Instant::now();
                let lat_us = done.saturating_duration_since(frame.ready_at).as_micros().clamp(0, 10_000_000) as u32;
                let prev = engine.stats.latency_us.load(Ordering::Relaxed);
                engine.stats.latency_us.store(ewma(prev, lat_us), Ordering::Relaxed);
                engine.stats.latency_last_us.store(lat_us, Ordering::Relaxed);
                let prev = engine.stats.write_us.load(Ordering::Relaxed);
                engine.stats.write_us.store(ewma(prev, write_us), Ordering::Relaxed);
                engine.stats.frames_sent.fetch_add(1, Ordering::Relaxed);
                if let Some(fps) = send_meter.tick(done) {
                    engine.stats.sent_fps.store((fps * 1000.0) as u32, Ordering::Relaxed);
                }
            }
            Err(e) => {
                // A failed write means the handle is not reliable any more.
                engine.set_error(format!("USB write failed: {e}"));
                handle = None;
                led_count = 0;
                engine.stats.led_count.store(0, Ordering::Release);
                engine.stats.connected.store(false, Ordering::Release);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    // Shutdown: leave the strip dark, never on the last colour.
    if let Some(h) = handle.as_mut() {
        if led_count > 0 {
            let _ = h.send_solid([0, 0, 0], led_count);
        }
    }
    info!("sender thread stopped");
}
