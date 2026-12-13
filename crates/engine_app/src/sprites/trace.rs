//! A single editable convex shape from a sprite's source pixels (ADR 0125).
//! This runs on request, off the editor thread. See docs/research/2d-collider-tools.md.

use super::{Sprite, SpriteImage, quad, visit_pieces};
use crate::Collider2d;
use crate::assets::SpriteFrame;
use engine_assets::Image;
use engine_collision::fit::hull_2d;
use engine_core::math::{DVec2, Vec2};
use engine_render2d::Quad;
use engine_scene::SpriteImport;

impl Sprite {
    /// Trace one convex polygon in local metres for this frame, before any collider
    /// offset. Uses pixel edges, the pivot, both flips and the drawn pieces. Alpha is
    /// inclusive (minimum 1). The point budget is clamped to 3 through 8. Separate
    /// islands share a hull and reducing it can cut corners.
    ///
    /// Pass the decoded sheet and its effective import settings, including any
    /// Aseprite slices. Returns an empty vector for a clear frame, or `None` if
    /// the layout or source buffer is invalid. Validate the final shape in body
    /// space with [`Collider2d::world_outline`].
    ///
    /// ```
    /// use engine_app::Sprite;
    /// use engine_assets::Image;
    /// let pixel = Image { width: 1, height: 1, rgba: vec![255; 4] };
    /// let hull = Sprite::default().trace_collider(&pixel, &Default::default(), 26, 8);
    /// assert_eq!(hull.unwrap().len(), 4);
    /// ```
    pub fn trace_collider(
        &self,
        source: &Image,
        meta: &SpriteImport,
        alpha: u8,
        budget: usize,
    ) -> Option<Vec<Vec2>> {
        engine_profiler::zone!("app::sprite_collider");
        let (w, h) = (source.width, source.height);
        if w == 0
            || h == 0
            || (w as usize).checked_mul(h as usize)?.checked_mul(4)? != source.rgba.len()
            || !self.size.is_finite()
            || self.size.min_element() < 0.0
        {
            return None;
        }
        let mut image = SpriteImage::import(meta);
        image.size = Vec2::new(w as f32, h as f32);
        let frame = if self.image.part != 0 {
            meta.slice_of_part(self.image.part)
        } else {
            meta.slices
                .len()
                .checked_sub(1)
                .map(|last| (self.frame as usize).min(last))
        };
        if let Some(i) = frame {
            let slice = &meta.slices[i];
            let [x, y, width, height] = slice.rect;
            if width == 0 || height == 0 || x.checked_add(width)? > w || y.checked_add(height)? > h
            {
                return None;
            }
            image = image.framed(&SpriteFrame::from(slice));
        }
        let whole = quad(self, &image, &[1., 0., 0., 1., 0., 0.], None)?;
        if !whole.transform.is_finite() || !(image.size / image.pixels_per_unit).is_finite() {
            return None;
        }
        let mut points = Vec::new();
        visit_pieces::<true>(self, &image, &whole, |piece| {
            spans(source, &piece, alpha.max(1), &mut points)
        });
        if points.iter().any(|p| !p.is_finite()) {
            return None;
        }
        let hull = hull_2d(&mut points);
        let limit = budget.clamp(3, Collider2d::MAX_POINTS);
        Some(reduce(&hull, limit))
    }
}

// Return row spans clipped to the actual UV rectangle. For a flipped or
// partially repeated piece keep the signed interval for the inverse map.
fn spans(source: &Image, q: &Quad, alpha: u8, out: &mut Vec<DVec2>) {
    let edge = |uv: f32, side: u32| {
        let n = f64::from(side);
        let v = (f64::from(uv) * n).clamp(0.0, n);
        // Pixel-aligned slice boundaries round-trip through normalised f32 UVs.
        if (v - v.round()).abs() <= 4.0 * n * f64::from(f32::EPSILON) {
            v.round()
        } else {
            v
        }
    };
    let [a, b, c, d] = q.uv;
    let (u0, u1) = (edge(a, source.width), edge(c, source.width));
    let (v0, v1) = (edge(b, source.height), edge(d, source.height));
    if u0 == u1 || v0 == v1 || !q.transform.is_finite() {
        return;
    }
    let (x0, x1) = (u0.min(u1), u0.max(u1));
    let (y0, y1) = (v0.min(v1), v0.max(v1));
    let (start, end) = (x0.floor() as usize, x1.ceil() as usize);
    let stride = source.width as usize;
    let convert = |x: f64, y: f64| {
        let ux = (x - u0) / (u1 - u0) - 0.5;
        let uy = 0.5 - (y - v0) / (v1 - v0);
        q.transform.translation.as_dvec2()
            + q.transform.matrix2.x_axis.as_dvec2() * ux
            + q.transform.matrix2.y_axis.as_dvec2() * uy
    };
    // Top and bottom corners of each run suffice even with holes or split rows.
    let mut previous = None;
    let mut top = y0;
    let bottom = y1.ceil() as usize;
    for y in y0.floor() as usize..=bottom {
        let span = if y == bottom {
            None
        } else {
            let row = &source.rgba[(y * stride + start) * 4..(y * stride + end) * 4];
            let mut pixels = row.chunks_exact(4);
            pixels.position(|p| p[3] >= alpha).map(|left| {
                let right = pixels
                    .rposition(|p| p[3] >= alpha)
                    .map_or(left + 1, |r| left + 2 + r);
                (start + left, start + right)
            })
        };
        if span != previous {
            let at = (y as f64).clamp(y0, y1);
            if let Some((l, r)) = previous {
                let l = (l as f64).max(x0);
                let r = (r as f64).min(x1);
                out.extend([
                    convert(l, top),
                    convert(r, top),
                    convert(l, at),
                    convert(r, at),
                ]);
            }
            previous = span;
            top = at;
        }
    }
}

// Start at the leftmost vertex and the one furthest from it. Split the
// worst chord with a true hull vertex. The cyclic order never changes.
fn reduce(hull: &[DVec2], limit: usize) -> Vec<Vec2> {
    let n = hull.len();
    if n <= limit {
        return hull.iter().map(|p| p.as_vec2()).collect();
    }
    let mut far = 1;
    for i in 2..n {
        if hull[0].distance_squared(hull[i]) > hull[0].distance_squared(hull[far]) {
            far = i;
        }
    }
    let mut keep = Vec::with_capacity(limit + 1);
    keep.extend([0, far, n]);
    while keep.len() <= limit {
        let (mut best, mut split, mut pos) = (0., 0, 0);
        for (k, pair) in keep.windows(2).enumerate() {
            let (a, b) = (pair[0], pair[1]);
            let edge = hull[b % n] - hull[a];
            let scale = edge.length_recip();
            for i in (a + 1)..b {
                let distance = edge.perp_dot(hull[i] - hull[a]).abs() * scale;
                if distance > best {
                    (best, split, pos) = (distance, i, k + 1);
                }
            }
        }
        if split == 0 {
            break;
        }
        keep.insert(pos, split);
    }
    keep.pop();
    keep.into_iter().map(|i| hull[i].as_vec2()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_scene::{AssetRef, SliceImport};

    fn sheet(w: u32, h: u32, alpha: impl Fn(u32, u32) -> u8) -> Image {
        let mut rgba = Vec::new();
        for y in 0..h {
            for x in 0..w {
                rgba.extend([0, 0, 0, alpha(x, y)]);
            }
        }
        Image {
            width: w,
            height: h,
            rgba,
        }
    }

    fn import() -> SpriteImport {
        SpriteImport {
            pixels_per_unit: 1.,
            pivot: [0., 0.],
            ..Default::default()
        }
    }

    fn rect(points: &[Vec2], lo: [f32; 2], hi: [f32; 2]) {
        let expected = [
            Vec2::from(lo),
            Vec2::new(hi[0], lo[1]),
            Vec2::from(hi),
            Vec2::new(lo[0], hi[1]),
        ];
        for p in expected {
            assert!(
                points.iter().any(|q| q.abs_diff_eq(p, 0.00001)),
                "{points:?}, missing {p:?}"
            );
        }
        for &p in points {
            assert!(
                p.cmpge(Vec2::from(lo) - Vec2::splat(1e-5)).all()
                    && p.cmple(Vec2::from(hi) + Vec2::splat(1e-5)).all(),
                "{points:?}"
            );
        }
    }

    #[test]
    fn trace_threshold_is_inclusive_and_span_ends_are_cell_edges() {
        let src = sheet(7, 3, |x, y| {
            if y == 1 {
                match x {
                    1 => 26,
                    5 => 130,
                    _ => 0,
                }
            } else {
                0
            }
        });
        let s = Sprite::default();
        let trace = |a| s.trace_collider(&src, &import(), a, 8).unwrap();
        rect(&trace(26), [1., 1.], [6., 2.]);
        assert_eq!(trace(26), trace(0));
        rect(&trace(27), [5., 1.], [6., 2.]);
        assert!(trace(131).is_empty());
    }

    #[test]
    fn trace_uses_the_named_or_clamped_frame_with_pivot_flips_and_size() {
        let mut meta = import();
        meta.slices = vec![
            SliceImport {
                name: "left".into(),
                rect: [0, 0, 3, 4],
                ..Default::default()
            },
            SliceImport {
                name: "right".into(),
                rect: [3, 0, 4, 4],
                pivot: [0.5, 0.],
                ..Default::default()
            },
        ];
        let src = sheet(7, 4, |x, y| if (x, y) == (3, 0) || x < 3 { 255 } else { 0 });
        let mut s = Sprite {
            frame: 99,
            size: Vec2::new(8., 4.),
            ..Default::default()
        };
        rect(
            &s.trace_collider(&src, &meta, 1, 8).unwrap(),
            [-4., 3.],
            [-2., 4.],
        );
        s.frame = 0;
        s.flip_x = 1;
        s.flip_y = 1;
        s.image.part = AssetRef::part_hash("right");
        rect(
            &s.trace_collider(&src, &meta, 1, 8).unwrap(),
            [2., 0.],
            [4., 1.],
        );
        s.image.part = 0;
        rect(
            &s.trace_collider(&src, &meta, 1, 8).unwrap(),
            [-4., -2.],
            [4., 2.],
        );
    }

    #[test]
    fn trace_nine_slice_stretches_the_middle_and_tiling_clips_the_last_copy() {
        let mut meta = import();
        meta.slices.push(SliceImport {
            rect: [0, 0, 3, 3],
            pivot: [0., 0.],
            border: [1; 4],
            ..Default::default()
        });
        let src = sheet(3, 3, |x, y| if x == 1 && y == 1 { 255 } else { 0 });
        let mut s = Sprite {
            mode: Sprite::SLICED,
            size: Vec2::new(8., 6.),
            ..Default::default()
        };
        rect(
            &s.trace_collider(&src, &meta, 1, 8).unwrap(),
            [1., 1.],
            [7., 5.],
        );
        s.mode = Sprite::TILED;
        s.size = Vec2::new(16.5, 15.5);
        // The last column shows half the central pixel, the last row none.
        rect(
            &s.trace_collider(&src, &meta, 1, 8).unwrap(),
            [1., 1.],
            [16.5, 14.],
        );
        s.size = Vec2::new(15.5, 16.5);
        s.flip_x = 1;
        s.flip_y = 1;
        rect(
            &s.trace_collider(&src, &meta, 1, 8).unwrap(),
            [1., 1.],
            [14., 16.5],
        );
    }

    #[test]
    fn trace_matches_all_pixel_corners_on_small_masks() {
        for mask in 0..512_u32 {
            let src = sheet(3, 3, |x, y| {
                if (mask >> (y * 3 + x)) & 1 != 0 {
                    255
                } else {
                    0
                }
            });
            let mut corners = Vec::new();
            for i in 0..9 {
                if mask & (1 << i) != 0 {
                    let p = DVec2::new(f64::from(i % 3), f64::from(2 - i / 3));
                    corners.extend([p, p + DVec2::X, p + DVec2::Y, p + DVec2::ONE]);
                }
            }
            let expected = reduce(&hull_2d(&mut corners), 8);
            let got = Sprite::default()
                .trace_collider(&src, &import(), 1, 8)
                .unwrap();
            assert_eq!(got, expected, "mask {mask:09b}");
        }
    }

    #[test]
    fn trace_simplifies_to_a_deterministic_convex_subset() {
        let src = sheet(64, 64, |x, y| {
            if (x as i32 - 32).pow(2) + (y as i32 - 32).pow(2) < 900 {
                255
            } else {
                0
            }
        });
        let s = Sprite::default();
        let mut previous = Vec::new();
        for budget in 3..=8 {
            let points = s.trace_collider(&src, &import(), 1, budget).unwrap();
            assert_eq!(points.len(), budget);
            assert!(previous.iter().all(|q| points.contains(q)));
            assert_eq!(
                points,
                s.trace_collider(&src, &import(), 1, budget).unwrap()
            );
            for i in 0..budget {
                let (p, q, r) = (
                    points[i],
                    points[(i + 1) % budget],
                    points[(i + 2) % budget],
                );
                assert!((q - p).perp_dot(r - q) > 0.);
            }
            previous = points;
        }
        assert_eq!(
            previous,
            s.trace_collider(&src, &import(), 1, usize::MAX).unwrap()
        );
    }

    #[test]
    fn trace_rejects_malformed_sources() {
        let s = Sprite::default();
        let mut src = sheet(2, 2, |_, _| 255);
        let mut meta = import();
        meta.slices.push(SliceImport {
            rect: [u32::MAX, 0, 1, 1],
            ..Default::default()
        });
        assert!(s.trace_collider(&src, &meta, 1, 4).is_none());
        meta.slices.clear();
        meta.pivot[1] = f32::NAN;
        assert!(s.trace_collider(&src, &meta, 1, 4).is_none());
        src.rgba.pop();
        assert!(s.trace_collider(&src, &import(), 1, 4).is_none());
        src.width = u32::MAX;
        src.height = u32::MAX;
        assert!(s.trace_collider(&src, &import(), 1, 4).is_none());
    }

    #[test]
    #[ignore = "manual CPU measurement of a decoded sprite"]
    fn trace_timing() {
        for side in [64u32, 512, 2048] {
            let c = side as i32 / 2;
            let src = sheet(side, side, |x, y| {
                if (x as i32 - c).pow(2) + (y as i32 - c).pow(2) < (c - 4).pow(2) {
                    255
                } else {
                    0
                }
            });
            let mut times = Vec::new();
            let sprite = Sprite::default();
            let meta = import();
            for _ in 0..51 {
                let start = std::time::Instant::now();
                let result = std::hint::black_box(&sprite)
                    .trace_collider(&src, &meta, 26, 8)
                    .unwrap();
                times.push(start.elapsed());
                assert_eq!(result.len(), 8);
            }
            times.sort_unstable();
            eprintln!(
                "Trace {side} square, median {:?}, p95 {:?}",
                times[25], times[48]
            );
        }
    }
}
