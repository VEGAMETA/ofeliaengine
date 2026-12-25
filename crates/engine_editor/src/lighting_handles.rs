//! Interactive 6-face handles and probe-grid marker generation for lighting volumes
//! (E14.4, ADR 0073, ADR 0088):
//! - `ReflectionProbe` and `GiVolume` both author a centered oriented box (`half_extents`).
//! - Dragging any of the six faces moves that face along its outward normal while keeping
//!   the opposite face anchored (the entity translates by half the delta), honoring the
//!   editor's snapping rules, single-step Undo/Redo, and Escape cancel.
//! - **GI volume preview:** while dragging a `GiVolume` face, the drag updates only its
//!   preview transform and half-extents without mutating the ECS world until mouse release,
//!   so `Player::sync_probes` never stalls the GPU with `wait_idle()` mid-drag.

use crate::gizmo::{ViewProj, hit_plane};
use crate::handles::{SIDES, Side};
use crate::snap::{Quantity, Snapping};
use engine_core::math::{Affine3A, Vec2, Vec3};
use engine_ecs::{Entity, Transform};
use engine_render::gi::ProbeGrid;

/// Maximum probe grid markers drawn in the viewport overlay for a `GiVolume`.
pub(crate) const MAX_GI_GRID_MARKERS: usize = 1_024;
/// How near the pointer takes a handle, logical pixels.
const REACH: f32 = 8.0;
/// Minimum full extent along any axis, in metres.
const LEAST: f32 = 0.01;

/// Which lighting volume component owns the active handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LightingKind {
    /// A `ReflectionProbe` box (live updates during drag).
    ReflectionProbe,
    /// A `GiVolume` box (preview-only during drag, committed on mouse release).
    GiVolume,
}

/// Center of `side` in local entity space for a box centered on the entity.
fn side_middle(side: Side, half: Vec3) -> Vec3 {
    let mut p = Vec3::ZERO;
    p[side.axis] = if side.positive {
        half[side.axis]
    } else {
        -half[side.axis]
    };
    p
}

/// The active lighting volume's face handles this frame: its entity, kind, and each
/// camera-facing face's screen position (physical pixels).
#[derive(Debug, Default)]
pub(crate) struct LightingHandles {
    pub(crate) entity: Option<Entity>,
    pub(crate) kind: Option<LightingKind>,
    pub(crate) at: Vec<(Side, Vec2)>,
}

impl LightingHandles {
    /// Lays out the six face handles of `entity`'s box (`half_extents` in local space,
    /// placed at `world`) as `view` sees them, keeping faces oriented toward or edge-on to
    /// the camera.
    pub(crate) fn layout(
        &mut self,
        view: &ViewProj,
        entity: Entity,
        kind: LightingKind,
        world: Affine3A,
        half_extents: Vec3,
    ) {
        self.at.clear();
        self.entity = Some(entity);
        self.kind = Some(kind);
        let half = half_extents.abs().max(Vec3::splat(1e-3));
        for side in SIDES {
            let p = world.transform_point3(side_middle(side, half));
            let n = world.transform_vector3(side.normal()).normalize_or_zero();
            if n.dot((view.eye - p).normalize_or_zero()) < -0.05 {
                continue;
            }
            if let Some(s) = view.screen(p) {
                self.at.push((side, s));
            }
        }
    }

    /// Clears all handles (no lighting volume is active).
    pub(crate) fn clear(&mut self) {
        self.at.clear();
        self.entity = None;
        self.kind = None;
    }

    /// Nearest handle within reach of `at` (physical pixels) at UI `scale`.
    pub(crate) fn hit(&self, at: Vec2, scale: f32) -> Option<Side> {
        self.at
            .iter()
            .map(|&(side, p)| (side, p.distance(at)))
            .filter(|&(_, d)| d <= REACH * scale)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(side, _)| side)
    }
}

/// Active face drag on a `ReflectionProbe` or `GiVolume`.
#[derive(Debug, Clone)]
pub(crate) struct LightingDrag {
    pub(crate) entity: Entity,
    pub(crate) kind: LightingKind,
    pub(crate) side: Side,
    start_half: Vec3,
    start_local: Transform,
    parent_world: Affine3A,
    start_world: Affine3A,
    grab: Vec3,
    dir: Vec3,
    /// Undo merge token for the gesture.
    pub(crate) merge: u64,
    /// Set on Escape so the drag ignores further mouse movement until release.
    pub(crate) cancelled: bool,
    /// Whether the drag has moved from its starting bounds.
    pub(crate) dirty: bool,
    /// Latest half-extents (previewed for GI, applied live for reflection probes).
    pub(crate) preview_half: Vec3,
    /// Latest local translation (previewed for GI, applied live for reflection probes).
    pub(crate) preview_translation: Vec3,
    /// Current full size along the dragged axis (in local units), for the viewport label.
    pub(crate) value: f32,
}

impl LightingDrag {
    /// Starts dragging `side` of `entity` (`kind`), with initial `half_extents`, local
    /// transform `local`, parent global transform `parent_world`, and entity global
    /// transform `world`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        entity: Entity,
        kind: LightingKind,
        side: Side,
        half_extents: Vec3,
        local: Transform,
        parent_world: Affine3A,
        world: Affine3A,
        merge: u64,
    ) -> Self {
        let half = half_extents.abs().max(Vec3::splat(1e-3));
        let grab = world.transform_point3(side_middle(side, half));
        let dir = world
            .transform_vector3(side.normal())
            .try_normalize()
            .unwrap_or(Vec3::Y);
        Self {
            entity,
            kind,
            side,
            start_half: half,
            start_local: local,
            parent_world,
            start_world: world,
            grab,
            dir,
            merge,
            cancelled: false,
            dirty: false,
            preview_half: half,
            preview_translation: local.translation,
            value: half[side.axis] * 2.0,
        }
    }

    /// World transform of the previewed volume (respecting any parent hierarchy).
    pub(crate) fn preview_world(&self) -> Affine3A {
        let mut local = self.start_local;
        local.translation = self.preview_translation;
        self.parent_world * local.to_affine()
    }

    /// Cancels the drag, restoring preview fields to the starting bounds.
    pub(crate) fn cancel(&mut self) {
        self.cancelled = true;
        self.dirty = false;
        self.preview_half = self.start_half;
        self.preview_translation = self.start_local.translation;
        self.value = self.start_half[self.side.axis] * 2.0;
    }

    /// Updates the drag for pointer position `at` (physical pixels) and returns the new
    /// `(half_extents, local_translation)`. Keeps the opposite face anchored.
    pub(crate) fn change(
        &mut self,
        view: &ViewProj,
        at: Vec2,
        snap: &Snapping,
        invert: bool,
        round: bool,
    ) -> Option<(Vec3, Vec3)> {
        let toward = (view.eye - self.grab).normalize_or_zero();
        let plane = self.dir.cross(toward.cross(self.dir)).try_normalize()?;
        let free = (hit_plane(view.ray(at), self.grab, plane)? - self.grab).dot(self.dir);
        let unit = self
            .start_world
            .transform_vector3(self.side.normal())
            .length()
            .max(1e-6);
        let a = self.side.axis;
        let start_size = self.start_half[a] * 2.0;
        let raw = snap.snap(
            Quantity::Position,
            f64::from(start_size),
            f64::from(start_size + free / unit),
            invert,
            round,
        ) as f32;
        let length = ((raw * 1000.0).round() / 1000.0).max(LEAST);
        let delta = length - start_size;
        let mut half = self.start_half;
        half[a] = length * 0.5;
        let shift = self.side.normal() * (delta * 0.5);
        let translation = self.start_local.translation
            + self.start_local.rotation * (self.start_local.scale * shift);
        self.preview_half = half;
        self.preview_translation = translation;
        self.value = length;
        self.dirty = true;
        Some((half, translation))
    }
}

/// Computes integer strides `[sx, sy, sz]` so sampling `counts` visits at most
/// [`MAX_GI_GRID_MARKERS`] probe positions uniformly across the grid.
pub(crate) fn gi_grid_strides(counts: [u32; 3]) -> [u32; 3] {
    let mut strides = [1u32; 3];
    let sampled = |s: [u32; 3]| -> [u64; 3] {
        [
            u64::from(counts[0].div_ceil(s[0])),
            u64::from(counts[1].div_ceil(s[1])),
            u64::from(counts[2].div_ceil(s[2])),
        ]
    };
    loop {
        let n = sampled(strides);
        let total = n[0].saturating_mul(n[1]).saturating_mul(n[2]);
        if total <= MAX_GI_GRID_MARKERS as u64 {
            return strides;
        }
        // Increase the stride of whichever axis currently contributes the most samples.
        let mut axis = 0;
        if n[1] > n[axis] {
            axis = 1;
        }
        if n[2] > n[axis] {
            axis = 2;
        }
        if strides[axis] >= counts[axis].max(1) {
            return strides;
        }
        strides[axis] += 1;
    }
}

/// Appends depth-tested 3D cross markers for the probes of `grid` into `out` (capped at
/// [`MAX_GI_GRID_MARKERS`] markers, i.e. at most `3 * MAX_GI_GRID_MARKERS` line segments),
/// without allocating once `out` has capacity.
pub(crate) fn push_gi_grid_markers(grid: ProbeGrid, out: &mut Vec<[Vec3; 2]>) {
    let [cx, cy, cz] = grid.counts;
    if cx == 0 || cy == 0 || cz == 0 {
        return;
    }
    let [sx, sy, sz] = gi_grid_strides(grid.counts);
    let r = (grid.spacing.min_element() * 0.12).clamp(0.04, 0.25);
    let dx = Vec3::X * r;
    let dy = Vec3::Y * r;
    let dz = Vec3::Z * r;
    let mut drawn = 0usize;
    let mut z = 0u32;
    while z < cz {
        let pz = grid.origin.z + grid.spacing.z * z as f32;
        let mut y = 0u32;
        while y < cy {
            let py = grid.origin.y + grid.spacing.y * y as f32;
            let mut x = 0u32;
            while x < cx {
                if drawn >= MAX_GI_GRID_MARKERS {
                    return;
                }
                let p = Vec3::new(grid.origin.x + grid.spacing.x * x as f32, py, pz);
                out.push([p - dx, p + dx]);
                out.push([p - dy, p + dy]);
                out.push([p - dz, p + dz]);
                drawn += 1;
                x = x.saturating_add(sx);
            }
            y = y.saturating_add(sy);
        }
        z = z.saturating_add(sz);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::float_cmp)]

    use super::*;
    use crate::camera::OrbitCamera;
    use engine_core::math::Quat;

    fn view() -> ViewProj {
        let camera = OrbitCamera {
            target: Vec3::new(0.0, 1.0, 0.0),
            yaw: 0.5,
            pitch: 0.45,
            distance: 14.0,
            ..OrbitCamera::default()
        };
        ViewProj::new(&camera, [0, 0, 1280, 720])
    }

    #[test]
    fn lighting_handles_face_camera_and_hit_nearest() {
        let view = view();
        let mut h = LightingHandles::default();
        h.layout(
            &view,
            Entity::NULL,
            LightingKind::ReflectionProbe,
            Affine3A::IDENTITY,
            Vec3::new(2.0, 1.5, 2.0),
        );
        // Camera is in +X, +Y, +Z octant -> those three faces are visible.
        let sides: Vec<Side> = h.at.iter().map(|&(s, _)| s).collect();
        assert_eq!(sides, [SIDES[0], SIDES[2], SIDES[4]]);
        let (side, pos) = h.at[0];
        assert_eq!(h.hit(pos + Vec2::new(2.0, 2.0), 1.0), Some(side));
        assert_eq!(h.hit(pos + Vec2::new(25.0, 0.0), 1.0), None);
    }

    #[test]
    fn face_drag_moves_face_anchors_opposite_and_supports_cancel_and_parent() {
        let view = view();
        let snap = Snapping::default();
        let parent_world = Affine3A::from_rotation_translation(
            Quat::from_rotation_y(core::f32::consts::FRAC_PI_2),
            Vec3::new(2.0, 0.0, 0.0),
        );
        let local = Transform::from_xyz(1.0, 0.0, 0.0);
        let world = parent_world * local.to_affine();
        let half = Vec3::new(2.0, 1.0, 1.0);
        let mut drag = LightingDrag::start(
            Entity::NULL,
            LightingKind::GiVolume,
            SIDES[0],
            half,
            local,
            parent_world,
            world,
            7,
        );
        // Move +X face 1.0 m further outward in local space (world −Z because parent rotated 90° Y).
        let target = world.transform_point3(Vec3::new(3.0, 0.0, 0.0));
        let (new_half, new_translation) = drag
            .change(&view, view.screen(target).unwrap(), &snap, false, false)
            .unwrap();
        assert!((new_half.x - 2.5).abs() < 2e-3, "{new_half}");
        assert_eq!((new_half.y, new_half.z), (1.0, 1.0));
        // Opposite face (−X) stayed at local x = 1.0 − 2.0 = −1.0 -> new center is +1.5.
        assert!((new_translation.x - 1.5).abs() < 2e-3, "{new_translation}");
        assert!(drag.dirty);
        // Preview world reflects parent rotation + updated local translation.
        let pw = drag.preview_world();
        let expected_center = parent_world.transform_point3(new_translation);
        assert!(pw.translation.distance(expected_center.into()) < 1e-4);

        // Escape cancel restores original preview without mutating anything.
        drag.cancel();
        assert!(drag.cancelled);
        assert!(!drag.dirty);
        assert_eq!(drag.preview_half, half);
        assert_eq!(drag.preview_translation, local.translation);
    }

    #[test]
    fn gi_grid_markers_respect_exact_count_and_cap_at_1024() {
        let small = ProbeGrid::covering(Vec3::ZERO, Vec3::new(4.0, 2.0, 4.0), 1.0, 16_384);
        assert_eq!(small.counts, [5, 3, 5]);
        let mut lines = Vec::new();
        push_gi_grid_markers(small, &mut lines);
        assert_eq!(lines.len(), small.probe_count() as usize * 3);

        // Maximum 32x32x32 = 32,768 probes must cap at <= 1,024 markers (<= 3,072 lines).
        let huge = ProbeGrid::covering(Vec3::ZERO, Vec3::splat(62.0), 1.0, 32_768);
        assert!(huge.probe_count() > MAX_GI_GRID_MARKERS as u32);
        lines.clear();
        push_gi_grid_markers(huge, &mut lines);
        assert!(
            lines.len() <= MAX_GI_GRID_MARKERS * 3,
            "len={}",
            lines.len()
        );
        assert!(lines.len() >= 3 * 64, "too sparse: len={}", lines.len());
    }
}
