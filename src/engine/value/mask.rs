//! A mask on an effect: the effect shows only inside a shape — a rectangle,
//! an ellipse, or an outline drawn by hand — its edge feathered, or only
//! outside the shape. A blur over a face, a colour change on one corner.
//!
//! Positions are in UV of the frame the mask was drawn in: (0, 0) its top
//! left, (1, 1) its bottom right.
//!
//! A mask on a layer goes with the layer's picture: it also keeps how
//! Transform placed the layer when it was drawn ([`EffectMask::placed`]),
//! and is looked up, each frame, where that place is NOW — so the mask
//! moves, scales, turns and mirrors with the picture, its soft edge with
//! it, and while the layer stays as it was the mask is, to the pixel, where
//! it was drawn. A mask stayed where it was drawn in the frame: one drawn
//! round a person on a green screen was left behind when the layer was made
//! small and put in a corner (2026-12-09). A mask that comes without a
//! placement — drawn on the picture in Input Settings, set over the API,
//! saved by an older Nida — is taken as drawn on the layer as it is placed
//! at that moment.

use serde::{Deserialize, Serialize};

/// The effect that carries a layer's own mask (Input Settings → **Mask**):
/// it leaves the layer transparent, so masked it cuts a hole in the layer —
/// or, inverted, keeps only the shape. Kept last in the layer's chain, so
/// the hole goes through everything the effects before it drew.
pub const LAYER_MASK_EFFECT: &str = "cutout";

/// The most points a drawn outline keeps; a longer one is simplified.
pub const MAX_PATH_POINTS: usize = 64;

/// The most feather, in 1080ths of the frame's height.
pub const MAX_FEATHER: f32 = 500.0;

/// Where a mask is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MaskShape {
    /// A rectangle, by its left, top, width and height.
    Rectangle {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    /// The ellipse inside that rectangle — a circle, when it is square on
    /// the screen.
    Ellipse {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    /// An outline drawn by hand, closed back to its first point.
    Path { points: Vec<[f32; 2]> },
}

/// A mask: where, how soft its edge, and which side of it the effect is on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct EffectMask {
    pub shape: MaskShape,
    /// How soft the edge is: the width of the fade across it, in pixels of a
    /// 1080-line picture (whatever the size), half inside the shape and half
    /// outside. 0 is a clean edge.
    #[serde(default)]
    pub feather: f32,
    /// The effect outside the shape, and the picture as it was inside.
    #[serde(default)]
    pub invert: bool,
    /// How Transform placed the layer when the mask was drawn — each of the
    /// layer's Transforms, in the order of its chain (none: the picture
    /// filled the frame). The mask is drawn on the picture so placed, and
    /// goes where the picture goes. Left out (a mask just drawn in Input
    /// Settings, set over the API, or saved by an older Nida) the layer's
    /// placement of that moment is put here; an input's or Main's effect
    /// has no picture to move, and its mask stays where it says in the
    /// frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placed: Option<Vec<Placement>>,
}

/// How a Transform places a layer's picture in the frame: its centre moved
/// by `pos` (in frame widths and heights), mirrored (`flip`), scaled and
/// turned by `rotation` (radians) about its own centre.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Placement {
    pub pos: [f32; 2],
    pub scale: [f32; 2],
    #[serde(default)]
    pub rotation: f32,
    #[serde(default)]
    pub flip: [bool; 2],
}

impl Placement {
    /// Whether it leaves the picture where it is, filling the frame.
    #[must_use]
    pub fn is_neutral(&self) -> bool {
        let near = |v: f32, to: f32| (v - to).abs() < 1e-6;
        near(self.pos[0], 0.0)
            && near(self.pos[1], 0.0)
            && near(self.scale[0], 1.0)
            && near(self.scale[1], 1.0)
            && near(self.rotation, 0.0)
            && self.flip == [false, false]
    }

    /// Where it puts each point of the picture, in a frame `aspect` times
    /// as wide as high.
    #[must_use]
    pub fn places(&self, aspect: f32) -> Affine {
        Affine::placing(self.pos, self.scale, self.rotation, self.flip, aspect)
    }

    /// Where a picture placed by each of `placements` in turn ends up.
    #[must_use]
    pub fn all(placements: &[Self], aspect: f32) -> Affine {
        placements
            .iter()
            .fold(Affine::IDENTITY, |placed, next| placed.then(&next.places(aspect)))
    }

    /// Whether every number of it is one a picture can be placed by: none
    /// that is no number, no scale of nothing (a picture scaled to nothing
    /// is nowhere, and has no way back).
    #[must_use]
    pub fn is_sound(&self) -> bool {
        self.pos.iter().chain(&self.scale).chain([&self.rotation]).all(|v| v.is_finite())
            && self.scale.iter().all(|s| s.abs() >= 1e-4)
    }
}

/// A map of the plane, a point `(x, y)` to
/// `(a·x + b·y + tx, c·x + d·y + ty)` — between a frame's UV and the UV of
/// a picture placed in it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Affine {
    pub a: f32,
    pub b: f32,
    pub tx: f32,
    pub c: f32,
    pub d: f32,
    pub ty: f32,
}

impl Default for Affine {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Affine {
    /// Every point to itself.
    pub const IDENTITY: Self = Self { a: 1.0, b: 0.0, tx: 0.0, c: 0.0, d: 1.0, ty: 0.0 };

    /// Where Transform puts a point of the picture in the frame — the
    /// picture's centre moved by `pos` (in frame widths and heights), the
    /// picture mirrored (`flip`), scaled by `scale` and turned by
    /// `rotation` (radians) about its own centre; turned as pixels are
    /// square, in a frame `aspect` times as wide as high. The inverse of
    /// what `shaders/transform.fs` works out for each pixel.
    #[must_use]
    pub fn placing(pos: [f32; 2], scale: [f32; 2], rotation: f32, flip: [bool; 2], aspect: f32) -> Self {
        let aspect = if aspect.is_finite() && aspect > 0.0 { aspect } else { 1.0 };
        let (sin, cos) = rotation.sin_cos();
        let sx = scale[0] * if flip[0] { -1.0 } else { 1.0 };
        let sy = scale[1] * if flip[1] { -1.0 } else { 1.0 };
        let (a, b) = (cos * sx, -sin * sy / aspect);
        let (c, d) = (sin * sx * aspect, cos * sy);
        Self {
            a,
            b,
            // (The picture's centre, (0.5, 0.5), goes to the frame's plus `pos`.)
            tx: 0.5 + pos[0] - f32::midpoint(a, b),
            c,
            d,
            ty: 0.5 + pos[1] - f32::midpoint(c, d),
        }
    }

    /// Where `point` goes.
    #[must_use]
    pub fn apply(&self, [x, y]: [f32; 2]) -> [f32; 2] {
        [self.a * x + self.b * y + self.tx, self.c * x + self.d * y + self.ty]
    }

    /// This map, and then `next`.
    #[must_use]
    pub fn then(&self, next: &Self) -> Self {
        Self {
            a: next.a * self.a + next.b * self.c,
            b: next.a * self.b + next.b * self.d,
            tx: next.a * self.tx + next.b * self.ty + next.tx,
            c: next.c * self.a + next.d * self.c,
            d: next.c * self.b + next.d * self.d,
            ty: next.c * self.tx + next.d * self.ty + next.ty,
        }
    }

    /// The map back; the identity for one that has none (a picture scaled
    /// to nothing).
    #[must_use]
    pub fn inverse(&self) -> Self {
        let det = self.a * self.d - self.b * self.c;
        if !det.is_finite() || det.abs() < 1e-12 {
            return Self::IDENTITY;
        }
        let (a, b, c, d) = (self.d / det, -self.b / det, -self.c / det, self.a / det);
        Self { a, b, tx: -(a * self.tx + b * self.ty), c, d, ty: -(c * self.tx + d * self.ty) }
    }

    /// How much longer a short line is after the map — the same along and
    /// across where it scales evenly, their mean where it does not.
    #[must_use]
    pub fn stretch(&self) -> f32 {
        (self.a * self.d - self.b * self.c).abs().sqrt()
    }

    /// Whether upright rectangles stay upright (nothing is turned).
    #[must_use]
    pub fn upright(&self) -> bool {
        self.b.abs() < 1e-6 && self.c.abs() < 1e-6
    }

    /// Whether every point goes to itself, as near as matters.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        let near = |v: f32, to: f32| (v - to).abs() < 1e-6;
        near(self.a, 1.0) && near(self.d, 1.0) && near(self.b, 0.0) && near(self.c, 0.0) && near(self.tx, 0.0)
            && near(self.ty, 0.0)
    }
}


impl EffectMask {
    /// This mask fit to draw: numbers finite, feather within 0 to
    /// [`MAX_FEATHER`], a rectangle or ellipse the right way round, an
    /// outline of at most [`MAX_PATH_POINTS`]. `None` when nothing is left
    /// of it — no area, or an outline of fewer than three points.
    #[must_use]
    pub fn sanitized(self) -> Option<Self> {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        let feather = finite(self.feather).clamp(0.0, MAX_FEATHER);
        let area = |x: f32, y: f32, width: f32, height: f32| {
            let (x, y, width, height) = (finite(x), finite(y), finite(width), finite(height));
            // Drawn right to left or bottom to top: the same rectangle.
            let (x, width) = if width < 0.0 {
                (x + width, -width)
            } else {
                (x, width)
            };
            let (y, height) = if height < 0.0 {
                (y + height, -height)
            } else {
                (y, height)
            };
            (width > 0.0 && height > 0.0).then_some((x, y, width, height))
        };
        let shape = match self.shape {
            MaskShape::Rectangle {
                x,
                y,
                width,
                height,
            } => {
                let (x, y, width, height) = area(x, y, width, height)?;
                MaskShape::Rectangle {
                    x,
                    y,
                    width,
                    height,
                }
            }
            MaskShape::Ellipse {
                x,
                y,
                width,
                height,
            } => {
                let (x, y, width, height) = area(x, y, width, height)?;
                MaskShape::Ellipse {
                    x,
                    y,
                    width,
                    height,
                }
            }
            MaskShape::Path { points } => {
                let points: Vec<[f32; 2]> = points
                    .into_iter()
                    .filter(|p| p[0].is_finite() && p[1].is_finite())
                    .collect();
                let points = simplify(&points, MAX_PATH_POINTS);
                if points.len() < 3 {
                    return None;
                }
                MaskShape::Path { points }
            }
        };
        Some(Self {
            shape,
            feather,
            invert: self.invert,
            // (A placement with a number that is none is no placement: the
            // mask is taken as drawn on the layer as it stands.)
            placed: self
                .placed
                .filter(|placed| placed.iter().all(Placement::is_sound)),
        })
    }
}

/// An outline cut to at most `max` points, keeping its shape: the points
/// that matter least — those nearest the line between their neighbours —
/// go first (Ramer–Douglas–Peucker, the tolerance raised until few enough
/// are left).
pub fn simplify(points: &[[f32; 2]], max: usize) -> Vec<[f32; 2]> {
    if points.len() <= max {
        return points.to_vec();
    }
    let mut tolerance = 1e-4_f32;
    loop {
        let kept = douglas_peucker(points, tolerance);
        if kept.len() <= max {
            return kept;
        }
        tolerance *= 1.5;
    }
}

fn douglas_peucker(points: &[[f32; 2]], tolerance: f32) -> Vec<[f32; 2]> {
    fn distance(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-9 {
            return ((p[0] - a[0]).powi(2) + (p[1] - a[1]).powi(2)).sqrt();
        }
        ((p[0] - a[0]) * dy - (p[1] - a[1]) * dx).abs() / len
    }
    fn keep(points: &[[f32; 2]], tolerance: f32, out: &mut Vec<[f32; 2]>) {
        let (first, last) = (points[0], points[points.len() - 1]);
        let far = points[1..points.len() - 1]
            .iter()
            .enumerate()
            .map(|(i, &p)| (i + 1, distance(p, first, last)))
            .fold((0, 0.0_f32), |a, b| if b.1 > a.1 { b } else { a });
        if far.1 > tolerance {
            keep(&points[..=far.0], tolerance, out);
            out.pop();
            keep(&points[far.0..], tolerance, out);
        } else {
            out.push(first);
            out.push(last);
        }
    }
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut out = Vec::new();
    keep(points, tolerance, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `shaders/transform.fs` works out for a pixel of the frame: the
    /// point of the picture shown there.
    fn shader_says(uv: [f32; 2], pos: [f32; 2], scale: [f32; 2], rotation: f32, flip: [bool; 2], aspect: f32) -> [f32; 2] {
        let mut d = [uv[0] - 0.5 - pos[0], uv[1] - 0.5 - pos[1]];
        d[0] *= aspect;
        let (sa, ca) = (-rotation).sin_cos();
        d = [d[0] * ca - d[1] * sa, d[0] * sa + d[1] * ca];
        d[0] /= aspect;
        let mut p = [d[0] / scale[0] + 0.5, d[1] / scale[1] + 0.5];
        if flip[0] {
            p[0] = 1.0 - p[0];
        }
        if flip[1] {
            p[1] = 1.0 - p[1];
        }
        p
    }

    fn near(a: [f32; 2], b: [f32; 2]) -> bool {
        (a[0] - b[0]).abs() < 1e-4 && (a[1] - b[1]).abs() < 1e-4
    }

    /// Where Transform puts the picture is the way back of what its shader
    /// works out for each pixel — moved, scaled each way, turned (as pixels
    /// are square, in a wide frame), mirrored — and the way back of that is
    /// the shader's own.
    #[test]
    fn the_place_of_a_picture_is_the_way_back_of_transforms_shader() {
        let cases = [
            ([0.0, 0.0], [1.0, 1.0], 0.0, [false, false]),
            ([0.25, 0.25], [0.5, 0.5], 0.0, [false, false]),
            ([-0.3, 0.1], [0.4, 0.7], 0.0, [true, false]),
            ([0.1, -0.2], [1.5, 0.6], 0.7, [false, true]),
            ([0.0, 0.0], [0.5, 0.5], std::f32::consts::PI, [true, true]),
            ([0.33, 0.2], [2.0, 2.0], -1.2, [false, false]),
        ];
        for aspect in [16.0 / 9.0, 1.0, 3840.0 / 1024.0] {
            for (pos, scale, rotation, flip) in cases {
                let placing = Affine::placing(pos, scale, rotation, flip, aspect);
                let back = placing.inverse();
                for uv in [[0.0, 0.0], [1.0, 0.0], [0.3, 0.8], [0.5, 0.5], [0.9, 0.1]] {
                    let on_picture = shader_says(uv, pos, scale, rotation, flip, aspect);
                    assert!(near(back.apply(uv), on_picture), "{pos:?} {scale:?} {rotation} {flip:?} at {uv:?}");
                    assert!(near(placing.apply(on_picture), uv));
                }
            }
        }
        // Half the size in the bottom right quarter: the picture's corners.
        let placing = Affine::placing([0.25, 0.25], [0.5, 0.5], 0.0, [false, false], 16.0 / 9.0);
        assert!(near(placing.apply([0.0, 0.0]), [0.5, 0.5]) && near(placing.apply([1.0, 1.0]), [1.0, 1.0]));
        assert!((placing.stretch() - 0.5).abs() < 1e-6 && placing.upright() && !placing.is_identity());
        assert!(Affine::IDENTITY.then(&placing) == placing && Affine::IDENTITY.is_identity());
        // A picture scaled to nothing has no way back: every point stays.
        assert!(Affine::placing([0.0, 0.0], [0.0, 0.0], 0.0, [false, false], 1.0).inverse().is_identity());
    }

    /// Placements of a layer, one after the other, put the picture where
    /// each in turn moves it; one that leaves it where it is, is none; and
    /// a mask keeps the placement it was drawn under through being made fit
    /// to draw — but one with a number that is none.
    #[test]
    fn placements_follow_one_another_and_a_mask_keeps_its_own() {
        let aspect = 16.0 / 9.0;
        let half = Placement { pos: [0.25, 0.25], scale: [0.5, 0.5], rotation: 0.0, flip: [false, false] };
        let left = Placement { pos: [-0.25, 0.0], scale: [1.0, 1.0], rotation: 0.0, flip: [false, false] };
        let neutral = Placement { pos: [0.0, 0.0], scale: [1.0, 1.0], rotation: 0.0, flip: [false, false] };
        assert!(neutral.is_neutral() && !half.is_neutral() && !left.is_neutral());
        assert!(Placement::all(&[], aspect).is_identity() && neutral.places(aspect).is_identity());
        // Half the size into the bottom right quarter, then a quarter left.
        let both = Placement::all(&[half, left], aspect);
        assert!(near(both.apply([0.0, 0.0]), [0.25, 0.5]) && near(both.apply([1.0, 1.0]), [0.75, 1.0]));

        let mask = EffectMask {
            shape: MaskShape::Rectangle { x: 0.55, y: 0.65, width: 0.15, height: 0.2 },
            feather: 20.0,
            invert: true,
            placed: Some(vec![half, left]),
        };
        assert_eq!(mask.clone().sanitized(), Some(mask.clone()));
        let broken = Placement { rotation: f32::NAN, ..half };
        let kept = EffectMask { placed: Some(vec![half, broken]), ..mask.clone() }.sanitized().expect("a mask");
        assert_eq!(kept.placed, None, "no placement: taken as drawn on the layer as it stands");
        // Read from a show that says nothing of it — an older Nida's.
        let older: EffectMask = serde_json::from_str(
            r#"{"shape": {"kind": "ellipse", "x": 0.3, "y": 0.3, "width": 0.4, "height": 0.4}, "feather": 12.0}"#,
        )
        .expect("a mask");
        assert_eq!(older.placed, None);
        let written = serde_json::to_string(&older).expect("json");
        assert!(!written.contains("placed"), "{written}");
        let written = serde_json::to_string(&mask).expect("json");
        let read: EffectMask = serde_json::from_str(&written).expect("a mask");
        assert_eq!(read, mask);
    }

    #[test]
    fn a_rectangle_drawn_backwards_is_the_same_rectangle() {
        let mask = EffectMask {
            shape: MaskShape::Rectangle {
                x: 0.6,
                y: 0.5,
                width: -0.2,
                height: -0.3,
            },
            feather: 20.0,
            invert: false,
            placed: None,
        };
        match mask.sanitized().unwrap().shape {
            MaskShape::Rectangle {
                x,
                y,
                width,
                height,
            } => {
                assert!((x - 0.4).abs() < 1e-6 && (y - 0.2).abs() < 1e-6);
                assert!((width - 0.2).abs() < 1e-6 && (height - 0.3).abs() < 1e-6);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nothing_is_left_of_a_mask_without_area() {
        let flat = EffectMask {
            shape: MaskShape::Ellipse {
                x: 0.1,
                y: 0.1,
                width: 0.0,
                height: 0.5,
            },
            feather: 0.0,
            invert: false,
            placed: None,
        };
        assert!(flat.sanitized().is_none());
        let line = EffectMask {
            shape: MaskShape::Path {
                points: vec![[0.1, 0.1], [0.5, 0.5]],
            },
            feather: 0.0,
            invert: false,
            placed: None,
        };
        assert!(line.sanitized().is_none());
    }

    #[test]
    fn feather_is_kept_within_bounds() {
        let mask = EffectMask {
            shape: MaskShape::Rectangle {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            feather: f32::INFINITY,
            invert: true,
            placed: None,
        };
        let mask = mask.sanitized().unwrap();
        assert!(mask.feather.abs() < f32::EPSILON, "not finite: none");
        assert!(mask.invert);
    }

    #[test]
    fn a_long_drawn_outline_is_simplified_keeping_its_corners() {
        // A square drawn with 400 points along its sides.
        let mut points = Vec::new();
        for side in 0..4 {
            for i in 0..100 {
                let t = i as f32 / 100.0;
                points.push(match side {
                    0 => [0.2 + 0.6 * t, 0.2],
                    1 => [0.8, 0.2 + 0.6 * t],
                    2 => [0.8 - 0.6 * t, 0.8],
                    _ => [0.2, 0.8 - 0.6 * t],
                });
            }
        }
        let kept = simplify(&points, MAX_PATH_POINTS);
        assert!(
            kept.len() <= MAX_PATH_POINTS && kept.len() >= 4,
            "{}",
            kept.len()
        );
        for corner in [[0.8, 0.2], [0.8, 0.8], [0.2, 0.8]] {
            assert!(
                kept.iter()
                    .any(|p| (p[0] - corner[0]).abs() < 0.01 && (p[1] - corner[1]).abs() < 0.01),
                "corner {corner:?} kept: {kept:?}"
            );
        }
    }
}
