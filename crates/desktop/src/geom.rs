//! Logical rectangles, and the mapping between an image and the screen.
//!
//! This is the whole coordinate design, and it exists because a compositor will
//! not take the instruction a browser will. In a page we pin
//! `devicePixelRatio: 1` and the screenshot *is* the coordinate space. Here the
//! scale belongs to the output — measured on the machine this was written on,
//! `grim -o eDP-1` hands back 3840x2400 for a 1920x1200 logical rect while
//! `grim -o DP-1` is 1:1 — and a 5120-wide output is too big to send anyway.
//!
//! So the image is captured at a scale we choose and state, and every result
//! carries the arithmetic that turns an image pixel back into a screen point.
//! Never a ratio the reader has to infer.

use serde::Serialize;

/// A rectangle in the compositor's logical coordinate space — the space input
/// happens in, not the space pixels are counted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && i64::from(x) < i64::from(self.x) + i64::from(self.width)
            && i64::from(y) < i64::from(self.y) + i64::from(self.height)
    }

    pub fn intersect(self, other: Rect) -> Option<Rect> {
        let x0 = i64::from(self.x).max(i64::from(other.x));
        let y0 = i64::from(self.y).max(i64::from(other.y));
        let x1 = (i64::from(self.x) + i64::from(self.width))
            .min(i64::from(other.x) + i64::from(other.width));
        let y1 = (i64::from(self.y) + i64::from(self.height))
            .min(i64::from(other.y) + i64::from(other.height));
        let w = x1 - x0;
        let h = y1 - y0;
        if w <= 0 || h <= 0 {
            return None;
        }
        Some(Rect {
            x: x0.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            y: y0.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            width: w.min(i64::from(i32::MAX)) as i32,
            height: h.min(i64::from(i32::MAX)) as i32,
        })
    }
}

/// The scale to ask a backend to capture at, so the image's longest edge fits
/// `most`.
///
/// Never above 1: upscaling a screenshot invents detail and doubles the tokens
/// to say the same thing.
pub fn fit_scale(area: Rect, most: u32) -> f64 {
    let longest = area.width.max(area.height).max(1) as f64;
    (f64::from(most) / longest).min(1.0)
}

/// How an image relates to the screen it was taken from.
///
/// Built from the image that came back, **not** from the scale that was asked
/// for. A backend's rounding is its own business — `grim` returned 944 pixels
/// where multiplying and rounding said 945 — and a mapping that disagrees with
/// the image by even one pixel is a mapping every coordinate is read through.
/// The bytes are the truth; this measures them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// The logical area the image covers.
    pub area: Rect,
    /// The size of the image, as the image says it is.
    pub image: (u32, u32),
}

impl Mapping {
    pub fn new(area: Rect, image: (u32, u32)) -> Mapping {
        Mapping { area, image }
    }

    /// Logical pixels per image pixel, per axis. They can differ by a rounding
    /// step, and pretending otherwise is how a click drifts down a tall window.
    pub fn factors(&self) -> (f64, f64) {
        let per = |logical: i32, pixels: u32| {
            if pixels == 0 {
                1.0
            } else {
                f64::from(logical) / f64::from(pixels)
            }
        };
        (
            per(self.area.width, self.image.0),
            per(self.area.height, self.image.1),
        )
    }

    /// Where an image pixel is on the screen.
    pub fn to_screen(&self, ix: f64, iy: f64) -> (i32, i32) {
        let (fx, fy) = self.factors();
        let dx = (ix * fx)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        let dy = (iy * fy)
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        (
            self.area.x.saturating_add(dx),
            self.area.y.saturating_add(dy),
        )
    }

    fn one_to_one(&self) -> bool {
        self.image
            == (
                self.area.width.max(0) as u32,
                self.area.height.max(0) as u32,
            )
    }

    /// The arithmetic, in one line, for whoever has to do it.
    pub fn explain(&self) -> String {
        let (w, h) = self.image;
        if self.one_to_one() {
            return format!(
                "image {w}x{h} is the logical size — image + ({}, {}) = screen",
                self.area.x, self.area.y
            );
        }
        let (fx, fy) = self.factors();
        // One factor when the axes agree to within a rounding step, two when
        // they genuinely differ. Stating one number that is wrong on an axis is
        // worse than stating two.
        let factor = if (fx - fy).abs() < 0.01 {
            format!("x {fx:.3}")
        } else {
            format!("x ({fx:.3}, {fy:.3})")
        };
        format!(
            "image {w}x{h} covers logical {}x{} at {},{} — image {factor} + ({}, {}) = screen",
            self.area.width, self.area.height, self.area.x, self.area.y, self.area.x, self.area.y,
        )
    }
}

/// Width and height out of a PNG's header.
///
/// Here rather than in the tool because the mapping is built from it, and a
/// capture whose size cannot be read is a capture whose coordinates cannot be
/// stated.
pub fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    Some((
        u32::from_be_bytes(bytes[16..20].try_into().ok()?),
        u32::from_be_bytes(bytes[20..24].try_into().ok()?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(width: i32, height: i32) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn a_small_area_is_asked_for_at_its_own_size() {
        assert_eq!(
            fit_scale(rect(800, 600), 1280),
            1.0,
            "upscaled a small window"
        );
        // The longest edge is what has to fit, not the width.
        assert_eq!(fit_scale(rect(600, 2400), 1200), 0.5);
        assert_eq!(
            fit_scale(
                Rect {
                    x: 1920,
                    y: 0,
                    width: 5120,
                    height: 1440
                },
                1280
            ),
            0.25
        );
        // A degenerate area still asks for something capturable.
        assert!(fit_scale(rect(0, 0), 1280) > 0.0);
    }

    #[test]
    fn a_one_to_one_capture_says_so_and_only_adds_the_origin() {
        let m = Mapping::new(
            Rect {
                x: 100,
                y: 50,
                width: 800,
                height: 600,
            },
            (800, 600),
        );
        assert_eq!(m.to_screen(0.0, 0.0), (100, 50));
        assert_eq!(m.to_screen(400.0, 300.0), (500, 350));
        assert!(
            m.explain().contains("is the logical size"),
            "{}",
            m.explain()
        );
    }

    /// The bug this design exists for: the backend's rounding, not ours. An
    /// image one pixel shorter than predicted must still map correctly.
    #[test]
    fn the_mapping_comes_from_the_image_that_came_back() {
        let area = Rect {
            x: 5494,
            y: 34,
            width: 1536,
            height: 1396,
        };
        // What grim actually returned where arithmetic said 945.
        let m = Mapping::new(area, (1280, 944));
        let (fx, fy) = m.factors();
        assert!((fx - 1.2).abs() < 0.001, "{fx}");
        assert!((fy - 1396.0 / 944.0).abs() < 0.001, "{fy}");
        // Both axes land inside the window, including the far corner.
        for (ix, iy) in [(0.0, 0.0), (640.0, 472.0), (1279.0, 943.0)] {
            let (sx, sy) = m.to_screen(ix, iy);
            assert!(
                area.contains(sx, sy),
                "({ix}, {iy}) mapped to ({sx}, {sy}), off the window"
            );
        }
    }

    #[test]
    fn a_downscaled_capture_states_the_factor_and_the_origin() {
        let m = Mapping::new(
            Rect {
                x: 1920,
                y: 0,
                width: 5120,
                height: 1440,
            },
            (1280, 360),
        );
        assert_eq!(m.to_screen(640.0, 180.0), (1920 + 2560, 720));
        let said = m.explain();
        assert!(said.contains("1280x360"), "{said}");
        assert!(said.contains("4.000"), "{said}");
        assert!(said.contains("(1920, 0) = screen"), "{said}");
    }

    /// Axes that genuinely differ get two numbers, because one of them would be
    /// wrong.
    #[test]
    fn axes_that_disagree_are_both_reported() {
        let m = Mapping::new(rect(1000, 500), (500, 100));
        let said = m.explain();
        assert!(said.contains("(2.000, 5.000)"), "{said}");
        assert_eq!(m.to_screen(100.0, 50.0), (200, 250));
    }

    #[test]
    fn a_zero_sized_image_does_not_divide_by_zero() {
        let m = Mapping::new(rect(100, 100), (0, 0));
        assert_eq!(m.factors(), (1.0, 1.0));
        assert_eq!(m.to_screen(10.0, 10.0), (10, 10));
    }

    #[test]
    fn a_png_header_gives_the_size_and_anything_else_gives_nothing() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1280u32.to_be_bytes());
        png.extend_from_slice(&944u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((1280, 944)));

        assert_eq!(png_size(b"not a png"), None);
        assert_eq!(png_size(b"\x89PNG\r\n\x1a\n"), None);
    }

    #[test]
    fn a_rect_knows_what_is_inside_it() {
        let r = Rect {
            x: 10,
            y: 20,
            width: 100,
            height: 50,
        };
        assert!(r.contains(10, 20));
        assert!(r.contains(109, 69));
        assert!(!r.contains(110, 70), "the far edge is exclusive");
        assert!(!r.contains(9, 20));
    }
}
