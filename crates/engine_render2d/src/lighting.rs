//! Light preparation for one orthographic 2D view (ADR 0125).
//!
//! A 32-pixel grid bounds the light loop for sprites of any size. A shadow row
//! stores the nearest blocker in each direction from a point or along parallel
//! rays across the view. The two shading paths use the same grid and blockers.

use crate::{Render2dError, View2d};
use engine_core::math::{Vec2, Vec3};
use engine_render::upload::UploadRing;

const CELL: u32 = 32;
pub(crate) const STRIP: u32 = 1024;

/// How one light uses blockers in the XY plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum Shadow2d {
    /// Ignore occluders.
    #[default]
    Off = 0,
    /// Compare the nearest depth sample.
    Hard = 1,
    /// Average five neighbouring visibility tests.
    Filtered = 2,
}

/// A 2D light's footprint in world space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LightShape2d {
    /// A disk with a smooth falloff towards its edge.
    Point {
        /// Light position in the XY plane.
        center: Vec2,
        /// Extent in world units.
        radius: f32,
    },
    /// A sector of a disk. Angles are half angles in radians.
    Spot {
        /// Light position in the XY plane.
        center: Vec2,
        /// Extent in world units.
        radius: f32,
        /// Direction the light travels.
        direction: Vec2,
        /// Fully lit half angle.
        inner: f32,
        /// Cutoff half angle, at most π.
        outer: f32,
    },
    /// Parallel rays across the view.
    Directional {
        /// Direction the light travels.
        direction: Vec2,
    },
}

/// A light above the sprite plane. Colours are linear.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Light2d {
    /// The region the light reaches.
    pub shape: LightShape2d,
    /// Radiance including intensity.
    pub color: Vec3,
    /// Height above the plane in world units. For parallel rays this is
    /// vertical drop per unit of horizontal travel.
    pub height: f32,
    /// Shadow filtering for polygon edges.
    pub shadow: Shadow2d,
}

impl Light2d {
    /// A point source half a radius above the sprites.
    pub fn point(center: Vec2, radius: f32, color: Vec3) -> Self {
        Self {
            shape: LightShape2d::Point { center, radius },
            color,
            height: 0.5 * radius,
            shadow: Shadow2d::Off,
        }
    }
    /// A parallel light at 45 degrees above the sprites.
    pub fn directional(direction: Vec2, color: Vec3) -> Self {
        Self {
            shape: LightShape2d::Directional { direction },
            color,
            height: 1.0,
            shadow: Shadow2d::Off,
        }
    }
}

/// Where to accumulate the lights.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LightPath2d {
    /// Shade at each sprite fragment. Preserves sharp shadows and normal maps.
    #[default]
    Direct,
    /// Sample a half-resolution diffuse light texture. Canvases without normal
    /// maps use a lean lookup shader; mixed canvases evaluate normal-mapped
    /// sprites per fragment without splitting batches.
    Texture,
}

/// Lights and occluders for a 2D view. Reuse across frames with [`Self::clear`].
#[derive(Default, Debug)]
pub struct Lighting2d {
    /// Uniform fill. `None` with no other lights selects ordinary unlit rendering.
    pub ambient: Option<Vec3>,
    /// Point, spot and directional sources.
    pub lights: Vec<Light2d>,
    /// Two-sided world-space edges. [`Self::polygon`] adds the sides of a loop.
    pub edges: Vec<[Vec2; 2]>,
    /// Light accumulation method.
    pub path: LightPath2d,
    gpu: Vec<GpuLight>,
    segments: Vec<[f32; 4]>,
    grid: Vec<u32>,
}

#[derive(Clone, Copy, Debug)]
#[repr(C, align(16))]
struct GpuLight {
    center: [f32; 2],
    inverse_radius2: f32,
    height: f32,
    color: [f32; 3],
    shadow: u32,
    direction: [f32; 2],
    outer_cos: f32,
    inverse_penumbra: f32,
    across_min: f32,
    across_inv: f32,
    _pad: [u32; 2],
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C, align(16))]
struct LightFrame {
    lights: u64,
    edges: u64,
    masks: u64,
    words: u32,
    columns: u32,
    origin: [f32; 2],
    dx: [f32; 2],
    dy: [f32; 2],
    inv_extent: [f32; 2],
    ambient: [f32; 3],
    bias: f32,
    edge_count: u32,
    plane_size: u32,
    map_size: [u32; 2],
}

const _: () = assert!(size_of::<GpuLight>() == 64 && size_of::<LightFrame>() == 96);

/// Pixel corner (0,0) in world space and the world displacements of one
/// target pixel. Invert the XY transform directly for views at any Z.
#[derive(Clone, Copy, Debug)]
struct Plane {
    origin: Vec2,
    dx: Vec2,
    dy: Vec2,
    extent: Vec2,
    x: Vec2,
    y: Vec2,
    offset: Vec2,
}

impl Plane {
    fn new(view: &View2d, extent: [u32; 2]) -> Option<Self> {
        let m = view.clip_from_world;
        let size = Vec2::new(extent[0] as f32, extent[1] as f32);
        if extent.contains(&0)
            || !m.is_finite()
            || m.x_axis.w != 0.0
            || m.y_axis.w != 0.0
            || m.w_axis.w == 0.0
        {
            return None;
        }
        let scale = size * (0.5 / m.w_axis.w);
        let x = m.x_axis.truncate().truncate() * scale;
        let y = m.y_axis.truncate().truncate() * scale;
        let offset = m.w_axis.truncate().truncate() * scale + size * 0.5;
        let det = x.perp_dot(y);
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        let dx = Vec2::new(y.y, -x.y) / det;
        let dy = Vec2::new(-y.x, x.x) / det;
        let origin = -dx * offset.x - dy * offset.y;
        if !origin.is_finite() || !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        Some(Self {
            origin,
            dx,
            dy,
            extent: size,
            x,
            y,
            offset,
        })
    }

    fn bounds(&self, center: Vec2, radius: f32) -> Option<(Vec2, Vec2)> {
        if !(center.is_finite() && radius > 0.0 && (radius * radius).is_normal()) {
            return None;
        }
        let p = self.x * center.x + self.y * center.y + self.offset;
        // Project a circle onto each screen axis, including camera rotation.
        let reach = Vec2::new(
            Vec2::new(self.x.x, self.y.x).length(),
            Vec2::new(self.x.y, self.y.y).length(),
        ) * radius;
        let lo = (p - reach).max(Vec2::ZERO);
        let hi = (p + reach).min(self.extent);
        (lo.x < hi.x && lo.y < hi.y).then_some((lo, hi))
    }
}

impl Lighting2d {
    /// Preserve the chosen path and the working storage.
    pub fn clear(&mut self) {
        self.ambient = None;
        self.lights.clear();
        self.edges.clear();
    }

    /// Whether this view needs the lighting pipelines.
    pub fn is_lit(&self) -> bool {
        self.ambient.is_some() || !self.lights.is_empty()
    }

    /// Close a polygon without allocating a temporary list. Winding is free.
    pub fn polygon(&mut self, points: &[Vec2]) {
        if points.len() < 3 {
            return;
        }
        let mut a = points[points.len() - 1];
        for &b in points {
            if a != b {
                self.edges.push([a, b]);
            }
            a = b;
        }
    }

    fn prepare(&mut self, view: &View2d, extent: [u32; 2]) -> Result<LightFrame, Render2dError> {
        engine_profiler::zone!("render2d::prepare_lights");
        let p = Plane::new(view, extent).ok_or(Render2dError::InvalidLightView)?;
        let columns = extent[0].div_ceil(CELL);
        let rows = extent[1].div_ceil(CELL);
        let mut frame = LightFrame {
            columns,
            origin: p.origin.to_array(),
            dx: p.dx.to_array(),
            dy: p.dy.to_array(),
            inv_extent: p.extent.recip().to_array(),
            ambient: self
                .ambient
                .filter(|v| v.is_finite())
                .unwrap_or(Vec3::ZERO)
                .max(Vec3::ZERO)
                .to_array(),
            bias: p.dx.length().max(p.dy.length()) * 0.5,
            plane_size: columns
                .checked_mul(rows)
                .ok_or(Render2dError::InvalidLightView)?,
            map_size: [extent[0].div_ceil(2), extent[1].div_ceil(2)],
            ..LightFrame::default()
        };
        self.gpu.clear();
        self.grid.clear();
        self.segments.clear();
        let mut shadows = false;
        for light in &self.lights {
            if !light.color.is_finite()
                || light.color.max_element() <= 0.0
                || !light.height.is_finite()
                || light.height <= 0.0
            {
                continue;
            }
            let mut item = GpuLight {
                center: [0.0; 2],
                inverse_radius2: 0.0,
                height: light.height,
                color: light.color.max(Vec3::ZERO).to_array(),
                shadow: light.shadow as u32,
                direction: [0.0; 2],
                outer_cos: -1.0,
                inverse_penumbra: 0.0,
                across_min: 0.0,
                across_inv: 0.0,
                _pad: [0; 2],
            };
            let (lo, hi) = match light.shape {
                LightShape2d::Directional { direction } => {
                    let Some(d) = direction.try_normalize() else {
                        continue;
                    };
                    item.direction = d.to_array();
                    let axis = Vec2::new(-d.y, d.x);
                    let a = p.dx.dot(axis) * p.extent.x;
                    let b = p.dy.dot(axis) * p.extent.y;
                    item.across_min = p.origin.dot(axis) + a.min(0.0) + b.min(0.0);
                    item.across_inv = (a.abs() + b.abs()).recip();
                    (Vec2::ZERO, p.extent)
                }
                LightShape2d::Spot { center, radius, .. }
                | LightShape2d::Point { center, radius } => {
                    let Some(bounds) = p.bounds(center, radius) else {
                        continue;
                    };
                    item.center = center.to_array();
                    item.inverse_radius2 = (radius * radius).recip();
                    if let LightShape2d::Spot {
                        direction,
                        inner,
                        outer,
                        ..
                    } = light.shape
                    {
                        let Some(d) = direction.try_normalize() else {
                            continue;
                        };
                        if !(inner.is_finite()
                            && outer.is_finite()
                            && inner >= 0.0
                            && outer >= inner
                            && outer > 0.0
                            && outer <= core::f32::consts::PI)
                        {
                            continue;
                        }
                        item.direction = d.to_array();
                        item.outer_cos = outer.cos();
                        item.inverse_penumbra = (inner.cos() - item.outer_cos).max(1e-6).recip();
                    }
                    bounds
                }
            };
            // Store one plane of cells per group of 32 visible lights. Growth
            // appends zero words and never changes the stride of earlier groups.
            let index = self.gpu.len();
            let plane = columns as usize * rows as usize;
            if index.is_multiple_of(32) {
                let Some(length) = self
                    .grid
                    .len()
                    .checked_add(plane)
                    .filter(|&n| n <= u32::MAX as usize)
                else {
                    return Err(Render2dError::InvalidLightView);
                };
                self.grid.resize(length, 0);
                frame.words += 1;
            }
            let x0 = lo.x as u32 / CELL;
            let x1 = (hi.x.ceil() as u32).div_ceil(CELL).min(columns);
            let y0 = lo.y as u32 / CELL;
            let y1 = (hi.y.ceil() as u32).div_ceil(CELL).min(rows);
            let bit = 1u32 << (index % 32);
            for y in y0..y1 {
                let base = index / 32 * plane + (y * columns) as usize;
                for cell in &mut self.grid[base + x0 as usize..base + x1 as usize] {
                    *cell |= bit
                }
            }
            shadows |= item.shadow != 0;
            self.gpu.push(item);
        }
        if shadows {
            for &[a, b] in &self.edges {
                let ab = b - a;
                if !a.is_finite() || !ab.is_finite() || a == b {
                    continue;
                }
                self.segments.push([a.x, a.y, ab.x, ab.y]);
            }
        }
        frame.edge_count = self
            .segments
            .len()
            .try_into()
            .map_err(|_| Render2dError::InvalidLightView)?;
        Ok(frame)
    }

    pub(crate) fn stage(
        &mut self,
        view: &View2d,
        extent: [u32; 2],
        ring: &mut UploadRing,
        max_rows: u32,
    ) -> Result<PreparedLights, Render2dError> {
        let mut frame = self.prepare(view, extent)?;
        let rows = u32::try_from(self.gpu.len()).map_err(|_| Render2dError::InvalidLightView)?;
        if frame.edge_count > 0 && rows > max_rows {
            return Err(Render2dError::InvalidLightView);
        }
        let full = Render2dError::RingFull {
            needed: (size_of_val(self.gpu.as_slice())
                + size_of_val(self.grid.as_slice())
                + size_of_val(self.segments.as_slice())
                + size_of::<LightFrame>()) as u64,
        };
        if !self.gpu.is_empty() {
            frame.lights = ring.push(&self.gpu).ok_or(full)?;
            frame.masks = ring.push(&self.grid).ok_or(full)?;
        }
        if frame.edge_count != 0 {
            frame.edges = ring.push(&self.segments).ok_or(full)?
        }
        let address = ring.push(core::slice::from_ref(&frame)).ok_or(full)?;
        Ok(PreparedLights {
            address,
            shadow_rows: if frame.edge_count == 0 { 0 } else { rows },
            surface: (self.path == LightPath2d::Texture && rows > 0).then_some(frame.map_size),
        })
    }
}

/// A view in the slot's upload ring.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PreparedLights {
    pub(crate) address: u64,
    pub(crate) shadow_rows: u32,
    pub(crate) surface: Option<[u32; 2]>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Camera2d;

    #[test]
    fn pixel_centres_return_to_their_world_positions() {
        let size = [327, 183];
        for view in [
            View2d::pixels(327, 183),
            Camera2d {
                center: Vec2::new(1.0, 2.0),
                pixels_per_unit: 13.0,
                rotation: 0.73,
            }
            .view(327, 183),
        ] {
            let plane = Plane::new(&view, size).unwrap();
            for pixel in [
                Vec2::splat(0.5),
                Vec2::new(87.5, 129.5),
                plane.extent - Vec2::splat(0.5),
            ] {
                let world = plane.origin + pixel.x * plane.dx + pixel.y * plane.dy;
                let clip = view.clip_from_world * world.extend(0.0).extend(1.0);
                let reprojected =
                    (clip.truncate().truncate() / clip.w * 0.5 + Vec2::splat(0.5)) * plane.extent;
                assert!(
                    (reprojected - pixel).length() < 0.0001,
                    "{world:?} {pixel:?} {reprojected:?}"
                );
            }
        }
        let mut view = View2d::pixels(32, 32);
        view.clip_from_world.x_axis = view.clip_from_world.y_axis;
        assert!(Plane::new(&view, [32, 32]).is_none());
    }

    #[test]
    fn only_visible_lights_take_mask_bits_and_groups_have_the_same_stride() {
        let mut scene = Lighting2d::default();
        let size = [65, 33];
        let view = View2d::pixels(65, 33);
        scene
            .lights
            .push(Light2d::point(Vec2::splat(-10.0), 1.0, Vec3::ONE));
        scene
            .lights
            .push(Light2d::point(Vec2::splat(f32::NAN), 2.0, Vec3::ONE));
        scene
            .lights
            .push(Light2d::directional(Vec2::ZERO, Vec3::ONE));
        for _ in 0..32 {
            scene
                .lights
                .push(Light2d::point(Vec2::new(7.0, 5.0), 1.0, Vec3::ONE));
        }
        scene
            .lights
            .push(Light2d::point(Vec2::new(64.5, 32.5), 0.4, Vec3::ONE));
        scene.lights.push(Light2d::directional(Vec2::Y, Vec3::ONE));
        let f = scene.prepare(&view, size).unwrap();
        assert_eq!((f.columns, f.words, f.plane_size), (3, 2, 6));
        assert_eq!(f.map_size, [33, 17]);
        assert_eq!(scene.gpu.len(), 34);
        assert_eq!(scene.grid, [u32::MAX, 0, 0, 0, 0, 0, 2, 2, 2, 2, 2, 3]);
        scene.clear();
        assert!(!scene.is_lit());
        scene.ambient = Some(Vec3::splat(0.5));
        assert!(scene.is_lit());
        let f = scene.prepare(&view, size).unwrap();
        assert_eq!(f.words, 0);
        assert_eq!(f.ambient, [0.5; 3]);
        assert!(scene.grid.is_empty());
    }

    #[test]
    fn parallel_rays_cover_the_rotated_view_and_edges_are_only_staged_for_shadows() {
        let mut scene = Lighting2d::default();
        scene.polygon(&[Vec2::ZERO, Vec2::X, Vec2::Y, Vec2::ZERO]);
        assert_eq!(scene.edges.len(), 3);
        scene.edges.push([Vec2::ZERO, Vec2::splat(f32::NAN)]);
        let direction = Vec2::new(4.0, -3.0);
        scene
            .lights
            .push(Light2d::directional(direction, Vec3::ONE));
        let view = Camera2d {
            center: Vec2::new(2.0, -5.0),
            pixels_per_unit: 16.0,
            rotation: -0.7,
        }
        .view(320, 180);
        let size = [320, 180];
        assert_eq!(scene.prepare(&view, size).unwrap().edge_count, 0);
        scene.lights[0].shadow = Shadow2d::Hard;
        assert_eq!(scene.prepare(&view, size).unwrap().edge_count, 3);
        let g = scene.gpu[0];
        let plane = Plane::new(&view, size).unwrap();
        let axis = direction.normalize().perp();
        let mut lo = f32::MAX;
        let mut hi = f32::MIN;
        for x in [0.0, 320.0] {
            for y in [0.0, 180.0] {
                let world = plane.origin + plane.dx * x + plane.dy * y;
                let u = (world.dot(axis) - g.across_min) * g.across_inv;
                lo = lo.min(u);
                hi = hi.max(u);
            }
        }
        assert!(lo.abs() < 1e-5 && (hi - 1.0).abs() < 1e-5);
    }
}
