//! Geometry primitives shared across the engine.
//!
//! All capture-space coordinates are expressed in **source pixels** of the
//! zoomed-out recording. Effects (zoom, redaction) are authored against this
//! space so they remain stable regardless of the final output framing.

use serde::{Deserialize, Serialize};

/// A point in source-pixel space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn lerp(self, other: Point, t: f64) -> Point {
        Point {
            x: self.x + (other.x - self.x) * t,
            y: self.y + (other.y - self.y) * t,
        }
    }

    pub fn distance(self, other: Point) -> f64 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        (dx * dx + dy * dy).sqrt()
    }
}

/// An axis-aligned rectangle in source-pixel space (`x`,`y` = top-left).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self { x, y, width, height }
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.x && p.x <= self.right() && p.y >= self.y && p.y <= self.bottom()
    }

    /// Clamp this rect so it stays fully inside `bounds`, preserving size where
    /// possible. If the rect is larger than `bounds` on an axis it is centered.
    pub fn clamp_inside(mut self, bounds: Rect) -> Rect {
        if self.width >= bounds.width {
            self.x = bounds.x + (bounds.width - self.width) / 2.0;
        } else {
            self.x = self.x.clamp(bounds.x, bounds.right() - self.width);
        }
        if self.height >= bounds.height {
            self.y = bounds.y + (bounds.height - self.height) / 2.0;
        } else {
            self.y = self.y.clamp(bounds.y, bounds.bottom() - self.height);
        }
        self
    }

    /// Linear interpolation between two rects (used for zoom animation).
    pub fn lerp(self, other: Rect, t: f64) -> Rect {
        Rect {
            x: self.x + (other.x - self.x) * t,
            y: self.y + (other.y - self.y) * t,
            width: self.width + (other.width - self.width) * t,
            height: self.height + (other.height - self.height) * t,
        }
    }
}

/// Integer pixel size, used for capture/output dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl Size {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub fn as_rect(self) -> Rect {
        Rect::new(0.0, 0.0, self.width as f64, self.height as f64)
    }

    pub fn aspect(self) -> f64 {
        self.width as f64 / self.height as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_keeps_rect_inside() {
        let bounds = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let r = Rect::new(1800.0, 1000.0, 400.0, 300.0).clamp_inside(bounds);
        assert!(r.right() <= 1920.0 + f64::EPSILON);
        assert!(r.bottom() <= 1080.0 + f64::EPSILON);
    }

    #[test]
    fn oversize_rect_is_centered() {
        let bounds = Rect::new(0.0, 0.0, 100.0, 100.0);
        let r = Rect::new(0.0, 0.0, 200.0, 50.0).clamp_inside(bounds);
        assert_eq!(r.x, -50.0);
    }
}
