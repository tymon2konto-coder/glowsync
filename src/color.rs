//! Colour science helpers: sRGB transfer functions, 3x3 matrices, CIE xy.
//!
//! All colour mixing in GlowSync happens in **linear light** (linear sRGB
//! primaries, D65 reference white). sRGB transfer is applied only at the two
//! ends: decoding captured pixels, and encoding LED drive is done by the
//! calibration gamma, not by sRGB.

use std::sync::LazyLock;

/// Relative luminance weights of linear sRGB (Rec. 709 / sRGB primaries).
pub const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// CIE xy of D65, the sRGB reference white.
pub const D65: [f32; 2] = [0.3127, 0.3290];
/// CIE xy primaries of sRGB / Rec. 709.
pub const SRGB_RED: [f32; 2] = [0.64, 0.33];
pub const SRGB_GREEN: [f32; 2] = [0.30, 0.60];
pub const SRGB_BLUE: [f32; 2] = [0.15, 0.06];

/// sRGB EOTF: encoded value 0..1 -> linear light 0..1 (exact piecewise curve).
#[inline]
pub fn srgb_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Inverse sRGB EOTF: linear light 0..1 -> encoded value 0..1.
#[inline]
pub fn linear_to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// Lookup table for every 8-bit sRGB code value.
pub static SRGB8_TO_LINEAR: LazyLock<[f32; 256]> =
    LazyLock::new(|| std::array::from_fn(|i| srgb_to_linear(i as f32 / 255.0)));

/// Decode one 8-bit sRGB channel code to linear light (table lookup).
#[inline]
pub fn srgb8_to_linear(v: u8) -> f32 {
    SRGB8_TO_LINEAR[v as usize]
}

/// Row-major 3x3 matrix.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mat3(pub [[f32; 3]; 3]);

impl Mat3 {
    pub const IDENTITY: Mat3 = Mat3([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);

    pub fn from_rows(rows: [[f32; 3]; 3]) -> Self {
        Mat3(rows)
    }

    pub fn diagonal(d: [f32; 3]) -> Self {
        Mat3([[d[0], 0.0, 0.0], [0.0, d[1], 0.0], [0.0, 0.0, d[2]]])
    }

    /// self * other
    pub fn mul(&self, other: &Mat3) -> Mat3 {
        let mut out = [[0.0f32; 3]; 3];
        for r in 0..3 {
            for c in 0..3 {
                out[r][c] = self.0[r][0] * other.0[0][c]
                    + self.0[r][1] * other.0[1][c]
                    + self.0[r][2] * other.0[2][c];
            }
        }
        Mat3(out)
    }

    /// self * v (column vector)
    #[inline]
    pub fn apply(&self, v: [f32; 3]) -> [f32; 3] {
        let m = &self.0;
        [
            m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
            m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
            m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
        ]
    }

    pub fn transpose(&self) -> Mat3 {
        let m = &self.0;
        Mat3([
            [m[0][0], m[1][0], m[2][0]],
            [m[0][1], m[1][1], m[2][1]],
            [m[0][2], m[1][2], m[2][2]],
        ])
    }

    pub fn determinant(&self) -> f32 {
        let m = &self.0;
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    }

    /// Matrix inverse, or None when singular.
    pub fn invert(&self) -> Option<Mat3> {
        let det = self.determinant();
        if det.abs() < 1e-12 {
            return None;
        }
        let m = &self.0;
        let cof = [
            [
                (m[1][1] * m[2][2] - m[1][2] * m[2][1]) / det,
                (m[0][2] * m[2][1] - m[0][1] * m[2][2]) / det,
                (m[0][1] * m[1][2] - m[0][2] * m[1][1]) / det,
            ],
            [
                (m[1][2] * m[2][0] - m[1][0] * m[2][2]) / det,
                (m[0][0] * m[2][2] - m[0][2] * m[2][0]) / det,
                (m[0][2] * m[1][0] - m[0][0] * m[1][2]) / det,
            ],
            [
                (m[1][0] * m[2][1] - m[1][1] * m[2][0]) / det,
                (m[0][1] * m[2][0] - m[0][0] * m[2][1]) / det,
                (m[0][0] * m[1][1] - m[0][1] * m[1][0]) / det,
            ],
        ];
        Some(Mat3(cof))
    }
}

/// CIE xy chromaticity -> XYZ with Y = 1.
pub fn xy_to_xyz(xy: [f32; 2]) -> [f32; 3] {
    let [x, y] = xy;
    if y.abs() < 1e-9 {
        return [0.0, 0.0, 0.0];
    }
    [x / y, 1.0, (1.0 - x - y) / y]
}

/// XYZ (any Y) -> CIE xy chromaticity.
pub fn xyz_to_xy(xyz: [f32; 3]) -> [f32; 2] {
    let sum = xyz[0] + xyz[1] + xyz[2];
    if sum.abs() < 1e-12 {
        return [0.0, 0.0];
    }
    [xyz[0] / sum, xyz[1] / sum]
}

/// Build the RGB -> XYZ matrix for given primaries and white point.
///
/// The columns are the XYZ of the primaries scaled so that RGB (1,1,1) maps
/// to the white point with Y = 1.
pub fn rgb_to_xyz_matrix(red: [f32; 2], green: [f32; 2], blue: [f32; 2], white: [f32; 2]) -> Mat3 {
    let r = xy_to_xyz(red);
    let g = xy_to_xyz(green);
    let b = xy_to_xyz(blue);
    let mut m = Mat3([[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]]);
    let w = xy_to_xyz(white);
    if let Some(inv) = m.invert() {
        let s = inv.apply(w);
        m = Mat3([
            [r[0] * s[0], g[0] * s[1], b[0] * s[2]],
            [r[1] * s[0], g[1] * s[1], b[1] * s[2]],
            [r[2] * s[0], g[2] * s[1], b[2] * s[2]],
        ]);
    }
    m
}

/// Keep the hue of a linear RGB colour while bringing it into 0..1:
/// if any channel is above 1, scale all channels by the same factor.
#[inline]
pub fn clip_preserve_hue(c: [f32; 3]) -> [f32; 3] {
    let m = c[0].max(c[1]).max(c[2]);
    if m <= 1.0 {
        [c[0].max(0.0), c[1].max(0.0), c[2].max(0.0)]
    } else {
        [c[0].max(0.0) / m, c[1].max(0.0) / m, c[2].max(0.0) / m]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_transfer_roundtrip() {
        for i in 0..=255u32 {
            let v = i as f32 / 255.0;
            let lin = srgb_to_linear(v);
            assert!((linear_to_srgb(lin) - v).abs() < 1e-4, "code {i}");
        }
        assert_eq!(srgb8_to_linear(0), 0.0);
        assert_eq!(srgb8_to_linear(255), 1.0);
        // Mid grey 128 is about 0.2159 linear.
        assert!((srgb8_to_linear(128) - 0.21586).abs() < 1e-4);
    }

    #[test]
    fn srgb_white_maps_to_d65() {
        let m = rgb_to_xyz_matrix(SRGB_RED, SRGB_GREEN, SRGB_BLUE, D65);
        let w = m.apply([1.0, 1.0, 1.0]);
        let xy = xyz_to_xy(w);
        assert!((xy[0] - D65[0]).abs() < 1e-4);
        assert!((xy[1] - D65[1]).abs() < 1e-6);
        assert!((w[1] - 1.0).abs() < 1e-5);
        // Pure green luminance in sRGB is 0.7152.
        let g = m.apply([0.0, 1.0, 0.0]);
        assert!((g[1] - 0.7152).abs() < 1e-3);
    }

    #[test]
    fn matrix_inverse_is_identity_product() {
        let m = Mat3([[2.0, 0.5, 0.1], [0.3, 1.5, 0.2], [0.1, 0.4, 1.2]]);
        let p = m.mul(&m.invert().unwrap());
        for r in 0..3 {
            for c in 0..3 {
                let want = if r == c { 1.0 } else { 0.0 };
                assert!((p.0[r][c] - want).abs() < 1e-5, "{} {}", r, c);
            }
        }
        assert!(Mat3([[1.0, 2.0, 3.0], [2.0, 4.0, 6.0], [0.0, 0.0, 1.0]]).invert().is_none());
    }

    #[test]
    fn clip_preserve_hue_keeps_ratio() {
        let c = clip_preserve_hue([2.0, 1.0, 0.5]);
        assert!((c[0] - 1.0).abs() < 1e-6);
        assert!((c[1] - 0.5).abs() < 1e-6);
        assert!((c[2] - 0.25).abs() < 1e-6);
        assert_eq!(clip_preserve_hue([0.2, 0.4, 0.1]), [0.2, 0.4, 0.1]);
        assert_eq!(clip_preserve_hue([-0.1, 0.4, 0.1]), [0.0, 0.4, 0.1]);
    }
}
