//! LED layout and screen zone mapping.
//!
//! A strip wraps three or four sides of the monitor. Users describe the
//! layout as seen from the FRONT of the screen:
//!
//! * LEDs per side: left, top, right, bottom (bottom may be 0),
//! * the start corner: where LED 1 sits,
//! * the direction: clockwise or counter-clockwise around the screen.
//!
//! Walking clockwise from the bottom-left corner, the perimeter goes: left
//! side bottom -> top, top side left -> right, right side top -> bottom,
//! bottom side right -> left. Each LED owns an equal slice of that perimeter;
//! its sample zone is the slice projected inward from the screen edge by
//! `depth`, starting `inset` inside the edge.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartCorner {
    BottomLeft,
    TopLeft,
    TopRight,
    BottomRight,
}

impl StartCorner {
    pub const ALL: [StartCorner; 4] = [
        StartCorner::BottomLeft,
        StartCorner::TopLeft,
        StartCorner::TopRight,
        StartCorner::BottomRight,
    ];
    pub fn label(self) -> &'static str {
        match self {
            StartCorner::BottomLeft => "bottom-left",
            StartCorner::TopLeft => "top-left",
            StartCorner::TopRight => "top-right",
            StartCorner::BottomRight => "bottom-right",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Clockwise,
    CounterClockwise,
}

impl Direction {
    pub const ALL: [Direction; 2] = [Direction::Clockwise, Direction::CounterClockwise];
    pub fn label(self) -> &'static str {
        match self {
            Direction::Clockwise => "clockwise",
            Direction::CounterClockwise => "counter-clockwise",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayoutConfig {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub start: StartCorner,
    pub direction: Direction,
    /// Sample zone depth as a fraction of the shorter screen dimension.
    pub depth: f32,
    /// Skip this fraction of the screen at the outer edge (bezel, borders).
    pub inset: f32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        let mut layout = Self::balanced(66, 3);
        layout.depth = 0.10;
        layout.inset = 0.02;
        layout
    }
}

impl LayoutConfig {
    /// Default split of `led_count` LEDs over `sides` sides (3 or 4): equal
    /// left and right, the rest on top, bottom empty for 3 sides or equal to
    /// top for 4 sides.
    pub fn balanced(led_count: u16, sides: u8) -> Self {
        let (left, top, right, bottom) = if sides >= 4 {
            let top = led_count / 4;
            let rest = led_count - top * 2;
            (rest / 2, top, rest - rest / 2, top)
        } else {
            let side = led_count / 4;
            let top = led_count - 2 * side;
            (side, top, side, 0)
        };
        Self {
            left,
            top,
            right,
            bottom,
            start: StartCorner::BottomLeft,
            direction: Direction::Clockwise,
            depth: 0.10,
            inset: 0.02,
        }
    }

    pub fn total(&self) -> u16 {
        self.left + self.top + self.right + self.bottom
    }

    pub fn sanitize(&mut self) {
        self.depth = if self.depth.is_finite() { self.depth.clamp(0.01, 0.5) } else { 0.10 };
        self.inset = if self.inset.is_finite() { self.inset.clamp(0.0, 0.3) } else { 0.02 };
        if self.inset + self.depth > 0.6 {
            self.depth = (0.6 - self.inset).max(0.01);
        }
    }
}

/// Pixel rectangle in the small capture frame, x1/y1 exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl PixelRect {
    pub fn width(&self) -> usize {
        self.x1 - self.x0
    }
    pub fn height(&self) -> usize {
        self.y1 - self.y0
    }
    pub fn area(&self) -> usize {
        self.width() * self.height()
    }
}

/// One LED's position on the perimeter, in perimeter units 0..N.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LedPlacement {
    pub side: Side,
    /// 0..1 along the side, in clockwise order from the side's start corner.
    pub t: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Top,
    Right,
    Bottom,
}

/// Ordered LED placements around the screen (index 0 = LED 1).
pub fn placements(layout: &LayoutConfig) -> Vec<LedPlacement> {
    let (l, t, r, b) = (layout.left as f32, layout.top as f32, layout.right as f32, layout.bottom as f32);
    let n = l + t + r + b;
    if n <= 0.0 {
        return Vec::new();
    }
    let count = n.round() as usize;
    let start = match layout.start {
        StartCorner::BottomLeft => 0.0,
        StartCorner::TopLeft => l,
        StartCorner::TopRight => l + t,
        StartCorner::BottomRight => l + t + r,
    };
    let dir = match layout.direction {
        Direction::Clockwise => 1.0f32,
        Direction::CounterClockwise => -1.0f32,
    };
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        // Centre of LED i's one-unit slice; `rem_euclid` wraps across the start.
        let u = (start + dir * (i as f32 + 0.5)).rem_euclid(n);
        let placement = if u < l {
            LedPlacement { side: Side::Left, t: u / l }
        } else if u < l + t {
            LedPlacement { side: Side::Top, t: (u - l) / t }
        } else if u < l + t + r {
            LedPlacement { side: Side::Right, t: (u - l - t) / r }
        } else {
            LedPlacement { side: Side::Bottom, t: (u - l - t - r) / b }
        };
        out.push(placement);
    }
    out
}

/// Sample zones for every LED, built for a frame of `width` x `height` pixels.
#[derive(Debug, Clone)]
pub struct ZoneMap {
    pub rects: Vec<PixelRect>,
    pub width: usize,
    pub height: usize,
}

impl ZoneMap {
    /// Build pixel zones for the given layout and small-frame size.
    /// Returns an error string when the layout does not match `led_count`.
    pub fn build(layout: &LayoutConfig, led_count: u16, width: usize, height: usize) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("capture frame has zero size".into());
        }
        let total = layout.total();
        if total != led_count {
            return Err(format!(
                "layout has {total} LEDs ({} + {} + {} + {}) but the strip has {led_count}",
                layout.left, layout.top, layout.right, layout.bottom
            ));
        }
        if total == 0 || total > 253 {
            return Err(format!("unsupported LED count {total}"));
        }
        let mut sanitized = layout.clone();
        sanitized.sanitize();
        let placements = placements(&sanitized);

        let w = width as f32;
        let h = height as f32;
        let inset_x = sanitized.inset * w;
        let inset_y = sanitized.inset * h;
        let depth = (sanitized.depth * w.min(h)).max(1.0);
        let slice = 1.0 / total as f32;

        let mut rects = Vec::with_capacity(placements.len());
        for p in &placements {
            // Slice along the side, clamped to the side's ends.
            let (a, b) = ((p.t - slice * 0.5).max(0.0), (p.t + slice * 0.5).min(1.0));
            let (fx0, fy0, fx1, fy1) = match p.side {
                Side::Left => (inset_x, h - b * h, inset_x + depth, h - a * h),
                Side::Top => (a * w, inset_y, b * w, inset_y + depth),
                Side::Right => (w - inset_x - depth, a * h, w - inset_x, b * h),
                Side::Bottom => (w - b * w, h - inset_y - depth, w - a * w, h - inset_y),
            };
            let x0 = fx0.floor().clamp(0.0, (width - 1) as f32) as usize;
            let y0 = fy0.floor().clamp(0.0, (height - 1) as f32) as usize;
            let x1 = (fx1.ceil().ceil() as usize).clamp(x0 + 1, width);
            let y1 = (fy1.ceil().ceil() as usize).clamp(y0 + 1, height);
            rects.push(PixelRect { x0, y0, x1, y1 });
        }
        Ok(Self {
            rects,
            width,
            height,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(left: u16, top: u16, right: u16, bottom: u16, start: StartCorner, direction: Direction) -> LayoutConfig {
        LayoutConfig { left, top, right, bottom, start, direction, depth: 0.1, inset: 0.02 }
    }

    #[test]
    fn clockwise_from_bottom_left_walks_left_top_right() {
        let l = layout(2, 4, 2, 0, StartCorner::BottomLeft, Direction::Clockwise);
        let p = placements(&l);
        assert_eq!(p.len(), 8);
        assert_eq!(p[0], LedPlacement { side: Side::Left, t: 0.25 });
        assert_eq!(p[1], LedPlacement { side: Side::Left, t: 0.75 });
        assert_eq!(p[2], LedPlacement { side: Side::Top, t: 0.125 });
        assert_eq!(p[5], LedPlacement { side: Side::Top, t: 0.875 });
        assert_eq!(p[6], LedPlacement { side: Side::Right, t: 0.25 });
        assert_eq!(p[7], LedPlacement { side: Side::Right, t: 0.75 });
    }

    #[test]
    fn counter_clockwise_from_bottom_left_walks_bottom_then_up() {
        let l = layout(2, 4, 2, 2, StartCorner::BottomLeft, Direction::CounterClockwise);
        let p = placements(&l);
        assert_eq!(p.len(), 10);
        // Counter-clockwise from the bottom-left corner: LED 1 sits just right
        // of the corner on the bottom side, then along the bottom, up the
        // right side, across the top right->left, and down the left side.
        assert_eq!(p[0].side, Side::Bottom);
        assert!((p[0].t - 0.75).abs() < 1e-6, "t = {}", p[0].t);
        assert_eq!(p[1], LedPlacement { side: Side::Bottom, t: 0.25 });
        assert_eq!(p[2], LedPlacement { side: Side::Right, t: 0.75 });
        assert_eq!(p[3], LedPlacement { side: Side::Right, t: 0.25 });
        assert_eq!(p[4], LedPlacement { side: Side::Top, t: 0.875 });
        assert_eq!(p[8], LedPlacement { side: Side::Left, t: 0.75 });
        assert_eq!(p[9], LedPlacement { side: Side::Left, t: 0.25 });
    }

    #[test]
    fn clockwise_from_bottom_right_walks_left_along_the_bottom_then_up() {
        let l = layout(2, 4, 2, 0, StartCorner::BottomRight, Direction::Clockwise);
        let p = placements(&l);
        // Clockwise from the bottom-right corner goes left along the bottom
        // (no bottom LEDs here, so the wrap lands on the left side), then up
        // the left side, across the top and down the right side.
        assert_eq!(p[0], LedPlacement { side: Side::Left, t: 0.25 });
        assert_eq!(p[1], LedPlacement { side: Side::Left, t: 0.75 });
        assert_eq!(p[2], LedPlacement { side: Side::Top, t: 0.125 });
        assert_eq!(p[7], LedPlacement { side: Side::Right, t: 0.75 });
    }

    #[test]
    fn zone_map_rejects_wrong_led_count() {
        let l = layout(2, 4, 2, 0, StartCorner::BottomLeft, Direction::Clockwise);
        let err = ZoneMap::build(&l, 9, 64, 36).unwrap_err();
        assert!(err.contains("strip has 9"), "{err}");
    }

    #[test]
    fn zones_sit_on_the_correct_screen_edges() {
        // 16 LEDs: 4 left, 8 top, 4 right; frame 160 x 90.
        let l = layout(4, 8, 4, 0, StartCorner::BottomLeft, Direction::Clockwise);
        let zones = ZoneMap::build(&l, 16, 160, 90).unwrap();
        assert_eq!(zones.rects.len(), 16);
        // LED 1: left side, bottom quarter -> near bottom-left, against left edge.
        let r0 = zones.rects[0];
        assert_eq!(r0.x0, 3); // inset 2% of 160 = 3.2 -> 3
        assert!(r0.x1 <= 3 + 10, "depth = 10% of 90 = 9 px, got {}", r0.x1 - r0.x0);
        assert!(r0.y0 > 60 && r0.y1 <= 90, "{r0:?}");
        // LED 4: top of the left side -> near top-left.
        let r3 = zones.rects[3];
        assert_eq!(r3.x0, 3);
        assert!(r3.y1 < 30, "{r3:?}");
        // LED 5: first top LED -> against top edge, left eighth of width.
        let r4 = zones.rects[4];
        assert!(r4.y0 < 5 && r4.x0 < 25 && r4.x1 <= 25, "{r4:?}");
        // LED 16: last right-side LED (slice 0.84..0.91) -> lower right edge,
        // not the last pixel row (the strip ends one slice before the corner).
        let r15 = zones.rects[15];
        assert!(r15.x1 >= 156 && r15.x1 <= 160, "{r15:?}");
        assert!(r15.y0 > 70 && r15.y1 < 90, "{r15:?}");
    }

    #[test]
    fn thin_frames_still_get_one_pixel_zones() {
        let l = layout(16, 34, 16, 0, StartCorner::BottomLeft, Direction::Clockwise);
        let zones = ZoneMap::build(&l, 66, 40, 22).unwrap();
        for r in &zones.rects {
            assert!(r.x1 > r.x0 && r.x1 <= 40, "{r:?}");
            assert!(r.y1 > r.y0 && r.y1 <= 22, "{r:?}");
        }
    }

    #[test]
    fn balanced_layouts_add_up() {
        for n in [65u16, 66, 71, 75, 78, 90] {
            let l3 = LayoutConfig::balanced(n, 3);
            assert_eq!(l3.total(), n);
            assert_eq!(l3.bottom, 0);
            assert!(l3.left + l3.top + l3.right == n);
            let l4 = LayoutConfig::balanced(n, 4);
            assert_eq!(l4.total(), n);
        }
    }
}
