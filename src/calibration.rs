//! Colour calibration model.
//!
//! The calibration maps **linear sRGB** colour (what the monitor shows) to
//! **linear LED light** (what the strip must emit so the wall looks the same).
//! It has three parts:
//!
//! 1. `wb`: per-channel white balance gains in linear light (true white).
//! 2. `ccm`: a 3x3 colour correction matrix (linear sRGB -> linear LED light).
//! 3. `gamma`: the LED output gamma. Drive = light^(1/gamma). The default 2.2
//!    matches the typical LED response so a linear ramp in light comes out
//!    perceptually even; a higher value brightens mid-tones, a lower value
//!    darkens them.
//!
//! The wizard adjusts `wb` by eye (or `ccm` too). If you own a colorimeter or
//! a colour-accurate phone app, enter the measured CIE xy of the LED red,
//! green, blue and white, and [`Calibration::ccm_from_measurements`] computes
//! the matrix that reproduces the screen's colours.

use serde::{Deserialize, Serialize};

use crate::color::{D65, Mat3, SRGB_BLUE, SRGB_GREEN, SRGB_RED, rgb_to_xyz_matrix, xy_to_xyz};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Calibration {
    /// White balance gains (R, G, B) in linear light, 0..=4.
    pub wb: [f32; 3],
    /// Colour correction matrix, linear sRGB -> linear LED light.
    pub ccm: [[f32; 3]; 3],
    /// LED output gamma, 0.5..=4.0. Drive = light^(1/gamma).
    pub gamma: f32,
}

impl Default for Calibration {
    fn default() -> Self {
        Self {
            wb: [1.0, 1.0, 1.0],
            ccm: Mat3::IDENTITY.0,
            gamma: 2.2,
        }
    }
}

impl Calibration {
    /// True when no white balance or matrix correction is set.
    pub fn is_neutral(&self) -> bool {
        self.wb == [1.0, 1.0, 1.0] && self.ccm == Mat3::IDENTITY.0
    }

    /// Combined linear matrix: `ccm * diag(wb)`.
    pub fn matrix(&self) -> Mat3 {
        let ccm = Mat3(self.ccm);
        ccm.mul(&Mat3::diagonal(self.wb))
    }

    /// Clamp values into safe ranges. Returns true when something changed.
    pub fn sanitize(&mut self) -> bool {
        let before = self.clone();
        for w in &mut self.wb {
            *w = if w.is_finite() { w.clamp(0.0, 4.0) } else { 1.0 };
        }
        for row in &mut self.ccm {
            for v in row {
                *v = if v.is_finite() { v.clamp(-4.0, 4.0) } else { 0.0 };
            }
        }
        // An all-zero matrix would turn the strip black; fall back to identity.
        if Mat3(self.ccm).determinant().abs() < 1e-6 {
            self.ccm = Mat3::IDENTITY.0;
        }
        self.gamma = if self.gamma.is_finite() { self.gamma.clamp(0.5, 4.0) } else { 2.2 };
        *self != before
    }

    /// Compute the colour correction matrix from measured LED chromaticities.
    ///
    /// * `led_primaries`: CIE xy of the LED red, green and blue at full drive.
    /// * `led_white`: CIE xy of the LED white (R=G=B at full drive).
    /// * `target_white`: the white you want the wall to show (D65 for sRGB).
    ///
    /// The matrix maps linear sRGB to the LED drive (linear light) that
    /// produces the same XYZ as the screen pixel. White can map to values
    /// above 1 when the LED cannot reach the target white at full drive; the
    /// pipeline then scales that colour down without changing its hue.
    pub fn ccm_from_measurements(
        led_primaries: [[f32; 2]; 3],
        led_white: [f32; 2],
        target_white: [f32; 2],
    ) -> Option<Mat3> {
        let m_led = rgb_to_xyz_matrix(
            led_primaries[0],
            led_primaries[1],
            led_primaries[2],
            led_white,
        );
        let m_target = rgb_to_xyz_matrix(SRGB_RED, SRGB_GREEN, SRGB_BLUE, target_white);
        let inv_led = m_led.invert()?;
        Some(inv_led.mul(&m_target))
    }

    /// Replace `ccm` with the matrix for the measured primaries.
    pub fn set_from_measurements(
        &mut self,
        led_primaries: [[f32; 2]; 3],
        led_white: [f32; 2],
        target_white: [f32; 2],
    ) -> bool {
        match Self::ccm_from_measurements(led_primaries, led_white, target_white) {
            Some(m) => {
                self.ccm = m.0;
                true
            }
            None => false,
        }
    }

    /// Drive value (0..1) for a linear LED light target (0..1).
    #[inline]
    pub fn drive(&self, light: f32) -> f32 {
        light.clamp(0.0, 1.0).powf(1.0 / self.gamma)
    }
}

/// Chromaticity of sRGB white as the default target.
pub fn default_target_white() -> [f32; 2] {
    D65
}

/// XYZ helper used by tests and documentation.
pub fn white_xyz(primaries: [[f32; 2]; 3], white: [f32; 2]) -> [f32; 3] {
    rgb_to_xyz_matrix(primaries[0], primaries[1], primaries[2], white).apply([1.0, 1.0, 1.0])
}

/// CIE xy (D65) of the panel target for documentation strings.
pub fn target_xyz() -> [f32; 3] {
    xy_to_xyz(D65)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{SRGB8_TO_LINEAR, xyz_to_xy};

    const SRGB_PRIMARIES: [[f32; 2]; 3] = [SRGB_RED, SRGB_GREEN, SRGB_BLUE];

    fn assert_close(a: f32, b: f32, tol: f32, what: &str) {
        assert!((a - b).abs() < tol, "{what}: {a} != {b}");
    }

    #[test]
    fn default_calibration_is_identity() {
        let c = Calibration::default();
        assert!(c.is_neutral());
        let m = c.matrix();
        assert_eq!(m, Mat3::IDENTITY);
        assert!((c.drive(0.5) - 0.5f32.powf(1.0 / 2.2)).abs() < 1e-6);
    }

    #[test]
    fn matrix_multiplies_ccm_by_wb() {
        let c = Calibration {
            wb: [2.0, 0.5, 1.5],
            ccm: [[0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            gamma: 2.2,
        };
        // channel swap then gains: r' = g*0.5, g' = r*2.0, b' = b*1.5
        let out = c.matrix().apply([1.0, 1.0, 1.0]);
        assert_eq!(out, [0.5, 2.0, 1.5]);
    }

    #[test]
    fn measured_srgb_like_led_gives_identity() {
        let m = Calibration::ccm_from_measurements(SRGB_PRIMARIES, D65, D65).unwrap();
        for r in 0..3 {
            for c in 0..3 {
                let want = if r == c { 1.0 } else { 0.0 };
                assert_close(m.0[r][c], want, 1e-4, "identity entry");
            }
        }
    }

    #[test]
    fn cool_white_led_is_corrected_toward_d65() {
        // LED primaries equal sRGB, but the LED's own white is cooler than D65.
        let cool_white = [0.28, 0.29];
        let m = Calibration::ccm_from_measurements(SRGB_PRIMARIES, cool_white, D65).unwrap();
        let drive = m.apply([1.0, 1.0, 1.0]);
        // Emitted light = M_led * drive must be D65 white.
        let m_led = rgb_to_xyz_matrix(SRGB_RED, SRGB_GREEN, SRGB_BLUE, cool_white);
        let emitted = m_led.apply(drive);
        let xy = xyz_to_xy(emitted);
        assert_close(xy[0], D65[0], 1e-4, "x");
        assert_close(xy[1], D65[1], 1e-4, "y");
        // To warm a cool-white LED, blue drive must drop below green.
        assert!(drive[2] < drive[1], "blue drive {} should be below green {}", drive[2], drive[1]);
    }

    #[test]
    fn ccm_maps_white_to_target_for_real_led_gamut() {
        // Typical wide-gamut LED strip primaries, D65 white.
        let primaries = [[0.68, 0.31], [0.17, 0.72], [0.14, 0.05]];
        let white = [0.30, 0.31];
        let m = Calibration::ccm_from_measurements(primaries, white, D65).unwrap();
        let m_led = rgb_to_xyz_matrix(primaries[0], primaries[1], primaries[2], white);
        for code in [32u32, 128, 200, 255] {
            let lin = SRGB8_TO_LINEAR[code as usize];
            let drive = m.apply([lin, lin, lin]);
            let emitted = m_led.apply(drive);
            let xy = xyz_to_xy(emitted);
            assert_close(xy[0], D65[0], 2e-3, "x");
            assert_close(xy[1], D65[1], 2e-3, "y");
        }
    }

    #[test]
    fn degenerate_measurement_is_rejected() {
        // Blue primary equals red primary -> singular matrix.
        let bad = [[0.64, 0.33], [0.30, 0.60], [0.64, 0.33]];
        assert!(Calibration::ccm_from_measurements(bad, D65, D65).is_none());
    }

    #[test]
    fn sanitize_clamps_and_protects_black_strip() {
        let mut c = Calibration {
            wb: [9.0, -1.0, f32::NAN],
            ccm: [[0.0; 3]; 3],
            gamma: 0.0,
        };
        assert!(c.sanitize());
        assert_eq!(c.wb, [4.0, 0.0, 1.0]);
        assert_eq!(c.ccm, Mat3::IDENTITY.0);
        assert_eq!(c.gamma, 0.5);
        assert!(!c.sanitize());
    }
}
