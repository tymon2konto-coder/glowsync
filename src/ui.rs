//! Settings window (egui) and system tray.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use eframe::egui;
use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

use crate::calibration::Calibration;
use crate::capture::{MonitorInfo, monitors};
use crate::config::{ColorConfig, Config, HdrMode, SmoothingConfig};
use crate::engine::{Control, Engine, OutputMode};
use crate::sampling::{Direction, LayoutConfig, StartCorner};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Color,
    Layout,
    Calibration,
    Device,
    Stats,
}

#[derive(Clone, Copy)]
struct MeasuredInput {
    r: [f32; 2],
    g: [f32; 2],
    b: [f32; 2],
    white: [f32; 2],
    target: [f32; 2],
}

impl Default for MeasuredInput {
    fn default() -> Self {
        Self {
            // Typical wide-gamut LED strip; placeholders until the user measures.
            r: [0.68, 0.31],
            g: [0.17, 0.72],
            b: [0.14, 0.05],
            white: [0.30, 0.31],
            target: crate::color::D65,
        }
    }
}

struct TrayHandles {
    _tray: TrayIcon,
    show: muda::MenuId,
    sync: muda::MenuId,
    off: muda::MenuId,
    quit: muda::MenuId,
}

fn make_icon() -> tray_icon::Icon {
    ico::make_icon()
}

mod ico {
    /// 32x32 RGBA icon: a rounded square with a warm-to-cool glow.
    pub fn make_icon() -> tray_icon::Icon {
        let n = 32usize;
        let mut rgba = vec![0u8; n * n * 4];
        for y in 0..n {
            for x in 0..n {
                let fx = (x as f32 + 0.5) / n as f32;
                let fy = (y as f32 + 0.5) / n as f32;
                // distance from centre, rounded-square mask
                let dx = (fx - 0.5).abs() * 2.0;
                let dy = (fy - 0.5).abs() * 2.0;
                let d = (dx.powi(4) + dy.powi(4)).powf(0.25);
                let alpha = ((0.92 - d) / 0.10).clamp(0.0, 1.0);
                if alpha <= 0.0 {
                    continue;
                }
                // soft inner disc
                let r = ((fx - 0.5).powi(2) + (fy - 0.5).powi(2)).sqrt();
                let glow = (1.0 - r * 2.2).clamp(0.0, 1.0);
                let rr = (70.0 + 170.0 * glow + 15.0 * fx) as u8;
                let gg = (60.0 + 120.0 * glow + 60.0 * (1.0 - fy)) as u8;
                let bb = (120.0 + 130.0 * glow + 30.0 * (1.0 - fx)) as u8;
                let i = (y * n + x) * 4;
                rgba[i] = rr;
                rgba[i + 1] = gg;
                rgba[i + 2] = bb;
                rgba[i + 3] = (alpha * 255.0) as u8;
            }
        }
        tray_icon::Icon::from_rgba(rgba, n as u32, n as u32).expect("icon")
    }
}

pub struct GlowSyncApp {
    engine: Arc<Engine>,
    draft: Config,
    last_applied: Config,
    save_due: Option<Instant>,
    tab: Tab,
    monitors: Vec<MonitorInfo>,
    changed_monitors_at: Instant,
    patch: [u8; 3],
    meas: MeasuredInput,
    control: Control,
    pushed_control: Control,
    status: Option<(String, bool)>,
    tray: Option<TrayHandles>,
    quit_requested: bool,
    startup_ticks: u32,
}

impl GlowSyncApp {
    pub fn new(cc: &eframe::CreationContext<'_>, engine: Arc<Engine>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let draft = engine.config();
        let control = engine.control();
        let tray = match Self::build_tray() {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("tray icon not available: {e}");
                None
            }
        };
        Self {
            engine,
            last_applied: draft.clone(),
            draft,
            save_due: None,
            tab: Tab::Color,
            monitors: monitors(),
            changed_monitors_at: Instant::now(),
            patch: [255, 255, 255],
            meas: MeasuredInput::default(),
            control,
            pushed_control: control,
            status: None,
            tray,
            quit_requested: false,
            startup_ticks: 0,
        }
    }

    fn build_tray() -> anyhow::Result<TrayHandles> {
        let menu = Menu::new();
        let show = MenuItem::with_id("glowsync.show", "Show GlowSync", true, None);
        let sync = MenuItem::with_id("glowsync.sync", "Screen sync", true, None);
        let off = MenuItem::with_id("glowsync.off", "Turn LEDs off", true, None);
        let quit = MenuItem::with_id("glowsync.quit", "Quit", true, None);
        menu.append_items(&[
            &show,
            &PredefinedMenuItem::separator(),
            &sync,
            &off,
            &PredefinedMenuItem::separator(),
            &quit,
        ])?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("GlowSync - screen sync lighting")
            .with_icon(make_icon())
            .build()?;
        Ok(TrayHandles {
            _tray: tray,
            show: show.id().clone(),
            sync: sync.id().clone(),
            off: off.id().clone(),
            quit: quit.id().clone(),
        })
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        let Some(tray) = &self.tray else { return };
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == tray.show {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if ev.id == tray.sync {
                self.control.output = OutputMode::Sync;
                self.control.test_pattern = false;
                self.control.paused = false;
            } else if ev.id == tray.off {
                self.control.output = OutputMode::Off;
                self.control.test_pattern = false;
            } else if ev.id == tray.quit {
                self.quit_requested = true;
            }
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, error: bool) {
        self.status = Some((msg.into(), error));
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("GlowSync");
            ui.separator();
            let connected = self.engine.stats.connected.load(Ordering::Relaxed);
            let dot = if connected { egui::Color32::from_rgb(80, 220, 120) } else { egui::Color32::from_rgb(240, 90, 90) };
            let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
            ui.painter().circle_filled(rect.center(), 5.0, dot);
            let led_count = self.engine.stats.led_count.load(Ordering::Acquire);
            if connected {
                ui.label(format!("Strip connected, {led_count} LEDs"));
            } else {
                ui.label("Strip not connected");
            }
            ui.separator();
            let sync = self.control.output == OutputMode::Sync && !self.control.test_pattern;
            if ui.selectable_label(sync, "Screen sync").clicked() {
                self.control.output = OutputMode::Sync;
                self.control.test_pattern = false;
                self.control.paused = false;
            }
            let is_static = matches!(self.control.output, OutputMode::Static(_));
            if ui.selectable_label(is_static, "Static colour").clicked() {
                self.control.output = OutputMode::Static(self.patch);
                self.control.test_pattern = false;
            }
            if let OutputMode::Static(c) = self.control.output {
                let mut col = c;
                if ui.color_edit_button_srgb(&mut col).changed() {
                    self.patch = col;
                    self.control.output = OutputMode::Static(col);
                }
            }
            if ui.selectable_label(self.control.output == OutputMode::Off, "Off").clicked() {
                self.control.output = OutputMode::Off;
                self.control.test_pattern = false;
            }
            ui.separator();
            ui.checkbox(&mut self.control.paused, "Pause");
        });
    }

    fn tabs_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            for (tab, label) in [
                (Tab::Color, "Colour & motion"),
                (Tab::Layout, "LED layout"),
                (Tab::Calibration, "Calibration"),
                (Tab::Device, "Device"),
                (Tab::Stats, "Stats"),
            ] {
                ui.selectable_value(&mut self.tab, tab, label);
            }
        });
    }

    fn color_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(6.0);
            ui.strong("Colour");
            ui.label("Brightness is applied in linear light, so colours stay the same when you dim them.");
            ui.add(egui::Slider::new(&mut self.draft.color.brightness, 0.0..=1.0).text("Brightness (0..1)").fixed_decimals(2));
            ui.add(egui::Slider::new(&mut self.draft.color.saturation, 0.0..=2.0).text("Saturation (1 = normal)").fixed_decimals(2));
            ui.add(egui::Slider::new(&mut self.draft.color.black_level, 0.0..=0.15).text("Black level cut (linear)").fixed_decimals(3));
            ui.add(egui::Slider::new(&mut self.draft.calibration.gamma, 1.2..=3.2).text("LED gamma (2.2 typical)").fixed_decimals(2));
            ui.label("Higher gamma brightens mid-tones and deepens shadows; lower gamma makes them darker.");

            ui.add_space(10.0);
            ui.strong("Smoothing and flicker control");
            ui.label("Time constants are in milliseconds. 0 = respond at once. Release is slower than attack so bright flashes fade gently.");
            ui.add(egui::Slider::new(&mut self.draft.smoothing.attack_ms, 0.0..=200.0).text("Attack (toward brighter)").fixed_decimals(0));
            ui.add(egui::Slider::new(&mut self.draft.smoothing.release_ms, 0.0..=500.0).text("Release (toward darker)").fixed_decimals(0));
            ui.add(egui::Slider::new(&mut self.draft.smoothing.snap_delta, 0.0..=1.0).text("Scene-cut snap threshold (linear)").fixed_decimals(2));
            ui.label("A jump larger than the snap threshold skips smoothing, so scene cuts do not smear.");
            ui.add(egui::Slider::new(&mut self.draft.smoothing.deadband, 0..=8).text("Deadband (8-bit steps before resend)"));
            ui.checkbox(&mut self.draft.smoothing.dither, "Error-diffusion dithering (less banding in dark gradients)");

            ui.add_space(10.0);
            ui.strong("Screen capture");
            let monitor_label = self
                .monitors
                .iter()
                .find(|m| m.index == self.draft.capture.monitor)
                .map(|m| m.label())
                .unwrap_or_else(|| format!("monitor #{} (not attached?)", self.draft.capture.monitor));
            egui::ComboBox::from_label("Monitor").selected_text(monitor_label).show_ui(ui, |ui| {
                for m in &self.monitors {
                    ui.selectable_value(&mut self.draft.capture.monitor, m.index, m.label());
                }
            });
            ui.add(egui::Slider::new(&mut self.draft.capture.fps, 10..=144).text("Capture frame rate limit (fps)"));
            ui.add(egui::Slider::new(&mut self.draft.capture.small_width, 160..=640).step_by(20.0).text("Downscaled frame width (px, smaller = faster)"));
            egui::ComboBox::from_label("HDR handling")
                .selected_text(match self.draft.capture.hdr {
                    HdrMode::Auto => "Auto (scRGB / HDR10 / SDR)",
                    HdrMode::Off => "Off (treat as sRGB)",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.draft.capture.hdr, HdrMode::Auto, "Auto (scRGB / HDR10 / SDR)");
                    ui.selectable_value(&mut self.draft.capture.hdr, HdrMode::Off, "Off (treat as sRGB)");
                });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Reset colour + smoothing").clicked() {
                    self.draft.color = ColorConfig::default();
                    self.draft.smoothing = SmoothingConfig::default();
                }
                if ui.button("Refresh monitor list").clicked() {
                    self.monitors = monitors();
                    self.changed_monitors_at = Instant::now();
                }
            });
        });
    }

    fn layout_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            let device_leds = self.engine.stats.led_count.load(Ordering::Acquire);
            ui.add_space(6.0);
            ui.strong("LEDs on each side of the screen (seen from the front)");
            ui.label("The strip has three or four sides. Set how many LEDs sit on each side, where LED 1 is, and which way the strip runs.");
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut self.draft.layout.left).range(0..=120).prefix("left "));
                ui.add(egui::DragValue::new(&mut self.draft.layout.top).range(0..=120).prefix("top "));
                ui.add(egui::DragValue::new(&mut self.draft.layout.right).range(0..=120).prefix("right "));
                ui.add(egui::DragValue::new(&mut self.draft.layout.bottom).range(0..=120).prefix("bottom "));
            });
            let total = self.draft.layout.total();
            let ok = device_leds > 0 && total == device_leds;
            let colour = if ok || device_leds == 0 { egui::Color32::from_rgb(120, 220, 140) } else { egui::Color32::from_rgb(240, 110, 110) };
            ui.colored_label(
                colour,
                format!(
                    "Layout total: {total} LEDs. Strip reports: {} LEDs.",
                    if device_leds == 0 { "unknown (device not open)".to_string() } else { device_leds.to_string() }
                ),
            );
            if device_leds > 0 && total != device_leds {
                ui.colored_label(
                    egui::Color32::from_rgb(240, 170, 90),
                    "Screen sync and the test pattern stay off until the layout total matches the strip.",
                );
            }
            ui.horizontal(|ui| {
                if ui.add_enabled(device_leds > 0, egui::Button::new("Split evenly over 3 sides")).clicked() {
                    self.draft.layout = LayoutConfig::balanced(device_leds, 3);
                }
                if ui.add_enabled(device_leds > 0, egui::Button::new("Split evenly over 4 sides")).clicked() {
                    self.draft.layout = LayoutConfig::balanced(device_leds, 4);
                }
            });

            ui.add_space(8.0);
            egui::ComboBox::from_label("LED 1 is at the")
                .selected_text(self.draft.layout.start.label())
                .show_ui(ui, |ui| {
                    for s in StartCorner::ALL {
                        ui.selectable_value(&mut self.draft.layout.start, s, s.label());
                    }
                });
            egui::ComboBox::from_label("Strip runs")
                .selected_text(self.draft.layout.direction.label())
                .show_ui(ui, |ui| {
                    for d in Direction::ALL {
                        ui.selectable_value(&mut self.draft.layout.direction, d, d.label());
                    }
                });
            ui.add(egui::Slider::new(&mut self.draft.layout.depth, 0.02..=0.30).text("Sample depth (fraction of shorter screen side)").fixed_decimals(2));
            ui.add(egui::Slider::new(&mut self.draft.layout.inset, 0.0..=0.15).text("Edge inset (skips window borders)").fixed_decimals(2));

            ui.add_space(10.0);
            ui.checkbox(&mut self.control.test_pattern, "Show layout test pattern (screen sync paused)");
            ui.label("Test pattern, as seen from the front: LEFT side red, TOP side green, RIGHT side blue, BOTTOM side yellow, very last LED white.");
            ui.label("If the colours do not match the sides, change the side counts, start corner or direction until they do. Then untick this box.");
            ui.label("The test pattern is sent without calibration, so it shows the true wire colours.");
        });
    }

    fn apply_patch(&mut self, color: [u8; 3]) {
        self.patch = color;
        self.control.output = OutputMode::Static(color);
        self.control.test_pattern = false;
        self.control.paused = false;
    }

    fn calibration_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(6.0);
            ui.strong("True-white calibration");
            ui.label("1. Turn the room lights down. 2. Pick a patch below. The window shows the screen colour and the strip shows the same colour through the current calibration.");
            ui.label("3. Adjust the three white-balance gains until the light on the wall looks neutral and matches the patch. R raises/lowers red, G green, B blue.");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(160.0, 90.0), egui::Sense::hover());
                let c = egui::Color32::from_rgb(self.patch[0], self.patch[1], self.patch[2]);
                ui.painter().rect_filled(rect, 0.0, c);
                ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(1.0, egui::Color32::GRAY), egui::StrokeKind::Inside);
                ui.vertical(|ui| {
                    ui.label(format!("Screen patch: sRGB ({}, {}, {})", self.patch[0], self.patch[1], self.patch[2]));
                    ui.horizontal(|ui| {
                        if ui.button("White").clicked() {
                            self.apply_patch([255, 255, 255]);
                        }
                        if ui.button("Grey 50%").clicked() {
                            self.apply_patch([128, 128, 128]);
                        }
                        if ui.button("Grey 25%").clicked() {
                            self.apply_patch([64, 64, 64]);
                        }
                    });
                    ui.horizontal(|ui| {
                        if ui.button("Red").clicked() {
                            self.apply_patch([255, 0, 0]);
                        }
                        if ui.button("Green").clicked() {
                            self.apply_patch([0, 255, 0]);
                        }
                        if ui.button("Blue").clicked() {
                            self.apply_patch([0, 0, 255]);
                        }
                        if ui.button("Back to screen sync").clicked() {
                            self.control.output = OutputMode::Sync;
                            self.control.test_pattern = false;
                        }
                    });
                });
            });

            ui.add_space(8.0);
            ui.strong("White balance gains (linear light)");
            ui.add(egui::Slider::new(&mut self.draft.calibration.wb[0], 0.3..=2.0).text("Red gain").fixed_decimals(3));
            ui.add(egui::Slider::new(&mut self.draft.calibration.wb[1], 0.3..=2.0).text("Green gain").fixed_decimals(3));
            ui.add(egui::Slider::new(&mut self.draft.calibration.wb[2], 0.3..=2.0).text("Blue gain").fixed_decimals(3));
            if ui.button("Reset white balance").clicked() {
                self.draft.calibration.wb = [1.0, 1.0, 1.0];
            }

            ui.add_space(8.0);
            egui::CollapsingHeader::new("Colour correction matrix (3 x 3, linear sRGB -> linear LED light)").show(ui, |ui| {
                ui.label("Row 1 is red output, row 2 green output, row 3 blue output; columns are input R, G, B.");
                ui.horizontal(|ui| {
                    ui.label("R out:");
                    for c in 0..3 {
                        ui.add(egui::DragValue::new(&mut self.draft.calibration.ccm[0][c]).speed(0.005).range(-3.0..=3.0).fixed_decimals(3));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("G out:");
                    for c in 0..3 {
                        ui.add(egui::DragValue::new(&mut self.draft.calibration.ccm[1][c]).speed(0.005).range(-3.0..=3.0).fixed_decimals(3));
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("B out:");
                    for c in 0..3 {
                        ui.add(egui::DragValue::new(&mut self.draft.calibration.ccm[2][c]).speed(0.005).range(-3.0..=3.0).fixed_decimals(3));
                    }
                });
                if ui.button("Reset matrix to identity").clicked() {
                    self.draft.calibration.ccm = Calibration::default().ccm;
                }
            });

            ui.add_space(8.0);
            egui::CollapsingHeader::new("Compute the matrix from measured LED colours (colorimeter / phone)").show(ui, |ui| {
                ui.label("Measure the light on the wall: R, G, B at full drive, and W (white, R=G=B). Enter CIE xy. Target white is D65 for sRGB.");
                egui::Grid::new("measured_grid").num_columns(3).show(ui, |ui| {
                    ui.label("");
                    ui.label("x");
                    ui.label("y");
                    ui.end_row();
                    for (name, pair) in [
                        ("LED red", &mut self.meas.r),
                        ("LED green", &mut self.meas.g),
                        ("LED blue", &mut self.meas.b),
                        ("LED white", &mut self.meas.white),
                        ("Target white", &mut self.meas.target),
                    ] {
                        ui.label(name);
                        ui.add(egui::DragValue::new(&mut pair[0]).speed(0.001).range(0.0..=1.0).fixed_decimals(3));
                        ui.add(egui::DragValue::new(&mut pair[1]).speed(0.001).range(0.0..=1.0).fixed_decimals(3));
                        ui.end_row();
                    }
                });
                if ui.button("Compute matrix from measurements").clicked() {
                    let mut cal = self.draft.calibration.clone();
                    if cal.set_from_measurements([self.meas.r, self.meas.g, self.meas.b], self.meas.white, self.meas.target) {
                        cal.wb = [1.0, 1.0, 1.0];
                        self.draft.calibration = cal;
                        self.set_status("Matrix computed from measurements. White balance gains reset to 1.", false);
                    } else {
                        self.set_status("Could not compute a matrix: the three LED chromaticities are not a valid triangle.", true);
                    }
                }
                ui.label("Note: phone camera apps are not calibrated meters. Use them with care, or calibrate by eye above.");
            });
        });
    }

    fn device_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(6.0);
            let st = &self.engine.stats;
            let fw = st.firmware.load(Ordering::Relaxed);
            ui.strong("Device");
            ui.label(format!("Connected: {}", if st.connected.load(Ordering::Relaxed) { "yes" } else { "no" }));
            ui.label(format!("Strip LEDs: {}", st.led_count.load(Ordering::Acquire)));
            if fw != 0 {
                ui.label(format!("Firmware: {}.{}.{}", (fw >> 16) & 0xff, (fw >> 8) & 0xff, fw & 0xff));
            }
            ui.label(format!("Brightness register: {}", st.brightness_reg.load(Ordering::Relaxed)));
            ui.label(format!("Config file: {}", self.engine.config_path().display()));

            ui.add_space(8.0);
            ui.strong("USB transfer");
            ui.checkbox(&mut self.draft.device.merge_ranges, "Merge equal neighbouring LEDs into range records (fewer USB reports)");
            ui.label("A frame takes one 1 ms USB report per 64 bytes. A 66-LED per-LED frame is 6 reports = 6 ms; a merged or solid frame can be 1 report = 1 ms.");
            ui.add(egui::Slider::new(&mut self.draft.device.inter_report_delay_us, 0..=2000).text("Pause between reports of one frame (us)"));
            ui.label("0 = back-to-back (default, fastest and validated on the reference strip). Raise it only if a frame ever looks torn.");
            ui.add(egui::Slider::new(&mut self.draft.device.hardware_brightness, 5..=255).text("Controller brightness register (keep at 255)"));
            ui.label("Software brightness, white balance and gamma happen after this register, so keep it at 255 for full range and exact calibration.");

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Save config now").clicked() {
                    match self.engine.save_config() {
                        Ok(()) => self.set_status("Config saved.", false),
                        Err(e) => self.set_status(format!("Save failed: {e}"), true),
                    }
                }
                if ui.button("Reload from file").clicked() {
                    match self.engine.reload_config() {
                        Ok(cfg) => {
                            self.draft = cfg;
                            self.set_status("Config reloaded from file.", false);
                        }
                        Err(e) => self.set_status(format!("Reload failed: {e}"), true),
                    }
                }
                if ui.button("Reset ALL settings").clicked() {
                    self.draft = Config::default();
                    self.set_status("All settings reset to defaults and saved.", false);
                }
            });
        });
    }

    fn stats_tab(&mut self, ui: &mut egui::Ui) {
        let st = &self.engine.stats;
        let captured_fps = st.captured_fps.load(Ordering::Relaxed) as f32 / 1000.0;
        let sent_fps = st.sent_fps.load(Ordering::Relaxed) as f32 / 1000.0;
        let latency = st.latency_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let latency_last = st.latency_last_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let age = st.frame_age_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let process = st.process_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let write = st.write_us.load(Ordering::Relaxed) as f32 / 1000.0;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(6.0);
            ui.strong("Live statistics");
            egui::Grid::new("stats_grid").num_columns(2).striped(true).show(ui, |ui| {
                ui.label("Capture rate");
                ui.label(format!("{captured_fps:.1} fps"));
                ui.end_row();
                ui.label("USB send rate");
                ui.label(format!("{sent_fps:.1} fps"));
                ui.end_row();
                ui.label("Colour pipeline time (average)");
                ui.label(format!("{process:.3} ms per frame"));
                ui.end_row();
                ui.label("USB write time (average, includes report pacing)");
                ui.label(format!("{write:.2} ms per frame"));
                ui.end_row();
                ui.label("End-to-end latency: frame ready -> USB write done (average)");
                ui.label(format!("{latency:.2} ms (last {latency_last:.2} ms)"));
                ui.end_row();
                ui.label("Desktop image age: present -> acquired (average)");
                ui.label(format!("{age:.2} ms"));
                ui.end_row();
                ui.label("Frames captured");
                ui.label(format!("{}", st.frames_captured.load(Ordering::Relaxed)));
                ui.end_row();
                ui.label("Frames sent over USB");
                ui.label(format!("{}", st.frames_sent.load(Ordering::Relaxed)));
                ui.end_row();
                ui.label("Frames skipped by deadband (no visible change)");
                ui.label(format!("{}", st.frames_skipped.load(Ordering::Relaxed)));
                ui.end_row();
                ui.label("Frames replaced in mailbox (sender fell behind)");
                ui.label(format!("{}", st.frames_dropped.load(Ordering::Relaxed)));
                ui.end_row();
                ui.label("Device opens");
                ui.label(format!("{}", st.device_opens.load(Ordering::Relaxed)));
                ui.end_row();
            });
            ui.add_space(6.0);
            ui.label("End-to-end latency = time from the frame being ready after capture to the HID write returning. Add the USB report pacing (one report per 1 ms) and the monitor/panel delay to get the full wall-to-LED delay.");
            ui.label("UDP-free, queue-free design: the mailbox holds one frame, so the strip always gets the newest picture, never an old queued one.");
        });
    }
}

impl eframe::App for GlowSyncApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.startup_ticks += 1;
        if self.startup_ticks == 20 || self.changed_monitors_at.elapsed() > Duration::from_secs(30) {
            self.changed_monitors_at = Instant::now();
            let m = monitors();
            if m != self.monitors {
                self.monitors = m;
            }
        }

        self.poll_tray(&ctx);

        egui::Panel::top("top").show(ui, |ui| {
            self.top_bar(ui);
            ui.add_space(2.0);
            self.tabs_bar(ui);
        });

        egui::Panel::bottom("status").show(ui, |ui| {
            let st = &self.engine.stats;
            let err = st.last_error.lock().unwrap().clone();
            if let Some(e) = &err {
                ui.colored_label(egui::Color32::from_rgb(250, 120, 110), format!("Problem: {e}"));
            } else if let Some((msg, is_err)) = &self.status {
                ui.colored_label(
                    if *is_err { egui::Color32::from_rgb(250, 120, 110) } else { egui::Color32::from_rgb(130, 220, 150) },
                    msg,
                );
            } else {
                ui.label("Ready.");
            }
            let captured_fps = st.captured_fps.load(Ordering::Relaxed) as f32 / 1000.0;
            let sent_fps = st.sent_fps.load(Ordering::Relaxed) as f32 / 1000.0;
            let latency = st.latency_us.load(Ordering::Relaxed) as f32 / 1000.0;
            let write = st.write_us.load(Ordering::Relaxed) as f32 / 1000.0;
            ui.label(format!(
                "capture {captured_fps:.1} fps | USB {sent_fps:.1} fps | latency {latency:.2} ms | USB write {write:.2} ms"
            ));
        });

        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Color => self.color_tab(ui),
            Tab::Layout => self.layout_tab(ui),
            Tab::Calibration => self.calibration_tab(ui),
            Tab::Device => self.device_tab(ui),
            Tab::Stats => self.stats_tab(ui),
        });

        // Push control changes (mode, pause, test pattern) to the engine.
        if self.control != self.pushed_control {
            self.engine.set_control(self.control);
            self.pushed_control = self.control;
        }

        // Apply the config draft live, then save it after a short quiet period.
        let sanitized = self.engine.set_config(self.draft.clone());
        if sanitized != self.draft {
            self.draft = sanitized;
        }
        if self.draft != self.last_applied {
            self.last_applied = self.draft.clone();
            self.save_due = Some(Instant::now() + Duration::from_millis(600));
        }
        if let Some(due) = self.save_due {
            if Instant::now() >= due {
                self.save_due = None;
                if let Err(e) = self.engine.save_config() {
                    self.set_status(format!("Save failed: {e}"), true);
                }
            }
        }

        if self.quit_requested {
            self.engine.stop();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(80));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Turns the strip off (black frame) and joins the worker threads.
        self.engine.stop();
    }
}

/// Open the settings window. Returns when the user quits.
pub fn run(engine: Arc<Engine>) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 700.0])
            .with_min_inner_size([720.0, 540.0])
            .with_icon(egui::IconData {
                rgba: {
                    // Reuse the tray icon pixels via a temporary tray icon is not
                    // possible, so build the same pattern here.
                    let n = 32usize;
                    let mut rgba = vec![0u8; n * n * 4];
                    for y in 0..n {
                        for x in 0..n {
                            let fx = (x as f32 + 0.5) / n as f32;
                            let fy = (y as f32 + 0.5) / n as f32;
                            let dx = (fx - 0.5).abs() * 2.0;
                            let dy = (fy - 0.5).abs() * 2.0;
                            let d = (dx.powi(4) + dy.powi(4)).powf(0.25);
                            let alpha = ((0.92 - d) / 0.10).clamp(0.0, 1.0);
                            if alpha <= 0.0 {
                                continue;
                            }
                            let r = ((fx - 0.5).powi(2) + (fy - 0.5).powi(2)).sqrt();
                            let glow = (1.0 - r * 2.2).clamp(0.0, 1.0);
                            let i = (y * n + x) * 4;
                            rgba[i] = (70.0 + 170.0 * glow + 15.0 * fx) as u8;
                            rgba[i + 1] = (60.0 + 120.0 * glow + 60.0 * (1.0 - fy)) as u8;
                            rgba[i + 2] = (120.0 + 130.0 * glow + 30.0 * (1.0 - fx)) as u8;
                            rgba[i + 3] = (alpha * 255.0) as u8;
                        }
                    }
                    rgba
                },
                width: 32,
                height: 32,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "GlowSync",
        options,
        Box::new(move |cc| Ok(Box::new(GlowSyncApp::new(cc, engine)))),
    )
}
