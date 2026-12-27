//! Persistent configuration (TOML).
//!
//! The file lives next to the executable as `glowsync.toml`, or at the path
//! given with `--config`, or at `GLOWSYNC_CONFIG`. Unknown fields are rejected
//! so a typo in a key name does not silently do nothing.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::calibration::Calibration;
use crate::sampling::LayoutConfig;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub device: DeviceConfig,
    pub capture: CaptureConfig,
    pub layout: LayoutConfig,
    pub color: ColorConfig,
    pub smoothing: SmoothingConfig,
    pub calibration: Calibration,
    pub app: AppConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device: DeviceConfig::default(),
            capture: CaptureConfig::default(),
            layout: LayoutConfig::default(),
            color: ColorConfig::default(),
            smoothing: SmoothingConfig::default(),
            calibration: Calibration::default(),
            app: AppConfig::default(),
        }
    }
}

/// Window and Windows-startup options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AppConfig {
    /// The close button hides GlowSync to the tray and it keeps running.
    /// Quit from the tray menu. Off = the close button quits and turns the
    /// LEDs off.
    pub close_to_tray: bool,
    /// Per-user Windows startup entry: start GlowSync hidden in the tray when
    /// you sign in.
    pub start_with_windows: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            close_to_tray: true,
            start_with_windows: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceConfig {
    /// Collapse equal neighbouring LEDs into range records (fewer USB reports).
    pub merge_ranges: bool,
    /// Extra pause between reports of one frame, microseconds. 0 = back-to-back.
    pub inter_report_delay_us: u64,
    /// Controller brightness register (5..255). GlowSync sets it once at start
    /// and scales brightness in software.
    pub hardware_brightness: u8,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            merge_ranges: true,
            inter_report_delay_us: 0,
            hardware_brightness: 255,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HdrMode {
    /// Detect the desktop format and handle scRGB / HDR10 / SDR automatically.
    Auto,
    /// Always treat captured pixels as 8-bit sRGB (disable HDR handling).
    Off,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    /// Monitor index, 0 = first monitor in DXGI order.
    pub monitor: u32,
    /// Capture rate limit, 1..=240 frames per second.
    pub fps: u32,
    /// Width of the small GPU-downscaled frame that reaches the CPU, 80..=960.
    pub small_width: u32,
    pub hdr: HdrMode,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            monitor: 0,
            fps: 60,
            small_width: 320,
            hdr: HdrMode::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ColorConfig {
    /// Software brightness, 0..=1.
    pub brightness: f32,
    /// Saturation in linear light, 1 = unchanged, 0 = greyscale, 2 = double.
    pub saturation: f32,
    /// Black level cut in linear light, 0..=0.2.
    pub black_level: f32,
    /// Fraction of the brightest pixels in each LED zone that is ignored when
    /// sampling, 0..=0.5. Keeps a small bright object (cursor, icon, subtitle)
    /// from taking over the zone.
    pub detail_reject: f32,
    /// Share of each LED's colour that comes from its two neighbours, 0..=0.8.
    /// 0 = every LED keeps its own zone colour; higher softens colour edges.
    pub led_blend: f32,
    /// Near-black toe in linear light, 0..=0.05. A zone whose brightest source
    /// channel is below this fades smoothly to off (zero at a third of it), so
    /// a black screen keeps the LEDs dark while dark scenes stay lit. 0 = off.
    pub black_toe: f32,
    /// Cinematic boost on top of the faithful look, 0..=1. 0 = faithful to
    /// the screen. Higher values add saturation, slow the fade out and deepen
    /// the near-black cut.
    pub immersion: f32,
}

impl Default for ColorConfig {
    fn default() -> Self {
        Self {
            brightness: 1.0,
            saturation: 1.0,
            black_level: 0.0,
            detail_reject: 0.10,
            led_blend: 0.25,
            black_toe: 0.009,
            immersion: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SmoothingConfig {
    /// Time constant toward a brighter colour, milliseconds. 0 with release_ms
    /// = 0 turns smoothing off.
    pub attack_ms: f32,
    /// Time constant toward a darker colour, milliseconds.
    pub release_ms: f32,
    /// A per-LED jump larger than this share (0..1) of the current full-white
    /// output drive snaps at once. 1.0 = never snap, every change fades.
    pub snap_delta: f32,
    /// Do not resend a frame when no LED's un-dithered value changes by more
    /// than this (8-bit steps). Dither chatter alone never causes a resend.
    pub deadband: u8,
    /// Error-diffusion dithering of the 8-bit LED drive values (less banding).
    pub dither: bool,
}

impl Default for SmoothingConfig {
    fn default() -> Self {
        Self {
            attack_ms: 60.0,
            release_ms: 200.0,
            snap_delta: 0.70,
            deadband: 0,
            dither: true,
        }
    }
}

impl Config {
    /// Clamp every field into a safe range. Returns true when something changed.
    pub fn sanitize(&mut self) -> bool {
        let before = self.clone();
        self.device.inter_report_delay_us = self.device.inter_report_delay_us.min(10_000);
        self.device.hardware_brightness = self.device.hardware_brightness.clamp(5, 255);
        self.capture.fps = self.capture.fps.clamp(1, 240);
        self.capture.small_width = self.capture.small_width.clamp(80, 960);
        self.color.brightness = clamp_or(self.color.brightness, 0.0, 1.0, 1.0);
        self.color.saturation = clamp_or(self.color.saturation, 0.0, 3.0, 1.0);
        self.color.black_level = clamp_or(self.color.black_level, 0.0, 0.2, 0.0);
        self.color.detail_reject = clamp_or(self.color.detail_reject, 0.0, 0.5, 0.10);
        self.color.led_blend = clamp_or(self.color.led_blend, 0.0, 0.8, 0.25);
        self.color.black_toe = clamp_or(self.color.black_toe, 0.0, 0.05, 0.009);
        self.color.immersion = clamp_or(self.color.immersion, 0.0, 1.0, 0.0);
        self.smoothing.attack_ms = clamp_or(self.smoothing.attack_ms, 0.0, 1000.0, 60.0);
        self.smoothing.release_ms = clamp_or(self.smoothing.release_ms, 0.0, 2000.0, 200.0);
        self.smoothing.snap_delta = clamp_or(self.smoothing.snap_delta, 0.0, 2.0, 0.7);
        if self.smoothing.attack_ms <= 0.0 && self.smoothing.release_ms <= 0.0 {
            self.smoothing.snap_delta = self.smoothing.snap_delta.max(0.0);
        }
        self.layout.sanitize();
        self.calibration.sanitize();
        *self != before
    }

    /// Parse a config from TOML text and sanitize it.
    pub fn from_toml(text: &str) -> Result<Config> {
        let mut cfg: Config = toml::from_str(text).context("invalid config TOML")?;
        cfg.sanitize();
        Ok(cfg)
    }

    pub fn to_toml(&self) -> String {
        let header = "# GlowSync configuration. Restart or press Reload in the app after editing by hand.\n\n";
        format!("{header}{}", toml::to_string_pretty(self).unwrap_or_default())
    }

    /// Load from `path`, or write the default config there when it is missing.
    pub fn load_or_create(path: &Path) -> Result<Config> {
        if !path.exists() {
            let cfg = Config::default();
            cfg.save(path)?;
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        Config::from_toml(&text).with_context(|| format!("cannot parse {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).ok();
            }
        }
        std::fs::write(path, self.to_toml()).with_context(|| format!("cannot write {}", path.display()))
    }
}

fn clamp_or(v: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { fallback }
}

/// Default config location: next to the executable.
pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("GLOWSYNC_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    exe_dir.join("glowsync.toml")
}

/// Check that the layout matches the strip and describe problems in plain text.
pub fn layout_issue(cfg: &Config, led_count: u16) -> Option<String> {
    let total = cfg.layout.total();
    if total != led_count {
        Some(format!(
            "Layout has {total} LEDs ({} + {} + {} + {}) but the strip reports {led_count}. Adjust the side counts.",
            cfg.layout.left, cfg.layout.top, cfg.layout.right, cfg.layout.bottom
        ))
    } else if total > 253 {
        Some(format!("Layout has {total} LEDs; the protocol supports at most 253."))
    } else {
        None
    }
}

/// Fail fast helper used by CLI entry points.
pub fn ensure_valid_layout(cfg: &Config, led_count: u16) -> Result<()> {
    match layout_issue(cfg, led_count) {
        Some(msg) => bail!(msg),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roundtrips_through_toml() {
        let cfg = Config::default();
        let text = cfg.to_toml();
        let back = Config::from_toml(&text).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::from_toml("[color]\nbrightnes = 0.5\n").unwrap_err();
        assert!(format!("{err:#}").contains("brightnes"), "{err:#}");
    }

    #[test]
    fn missing_fields_take_defaults() {
        let cfg = Config::from_toml("[color]\nbrightness = 0.5\n").unwrap();
        assert_eq!(cfg.color.brightness, 0.5);
        assert_eq!(cfg.color.saturation, 1.0);
        assert_eq!(cfg.capture.fps, 60);
        assert_eq!(cfg.layout.total(), 66);
    }

    #[test]
    fn sanitize_clamps_wild_values() {
        let mut cfg = Config::default();
        cfg.capture.fps = 100000;
        cfg.color.brightness = 7.0;
        cfg.calibration.gamma = -3.0;
        cfg.layout.depth = 5.0;
        assert!(cfg.sanitize());
        assert_eq!(cfg.capture.fps, 240);
        assert_eq!(cfg.color.brightness, 1.0);
        assert_eq!(cfg.calibration.gamma, 0.5);
        assert!(cfg.layout.depth <= 0.5);
        assert!(!cfg.sanitize());
    }

    #[test]
    fn app_options_are_on_by_default_and_roundtrip() {
        let cfg = Config::default();
        assert!(cfg.app.close_to_tray);
        assert!(cfg.app.start_with_windows);
        let back = Config::from_toml("[app]\nclose_to_tray = false\n").unwrap();
        assert!(!back.app.close_to_tray);
        assert!(back.app.start_with_windows);
        // Old config files without [app] get both options on.
        let old = Config::from_toml("[color]\nbrightness = 0.2\n").unwrap();
        assert!(old.app.close_to_tray && old.app.start_with_windows);
    }

    #[test]
    fn layout_check_reports_mismatch() {
        let mut cfg = Config::default();
        assert!(layout_issue(&cfg, 66).is_none());
        assert!(layout_issue(&cfg, 65).unwrap().contains("66"));
        cfg.layout.left += 2;
        assert!(ensure_valid_layout(&cfg, 68).is_ok());
    }
}
