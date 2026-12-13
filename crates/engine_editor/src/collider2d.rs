//! The scene's 2D collision shapes in the viewport (ADR 0125, E13-5).
//! Keep the line storage across frames. The selection needs no scene query.

use crate::gizmo::ViewProj;
use crate::{Quantity, Snapping};
use engine_app::{Body2d, Collider2d, ColliderOutline2d, ColliderShape2d, Motion2d};
use engine_core::math::{Affine3A, Mat2, Vec2, Vec3};
use engine_ecs::{Entity, QueryState, World};

type Colliders =
    QueryState<(Entity, &'static Collider2d), engine_ecs::Without<engine_runtime::Inactive>>;

/// Lines grouped like the 3D overlay: static, dynamic, kinematic, sensors.
#[derive(Default)]
pub(crate) struct Outlines {
    pub(crate) lines: [Vec<[Vec3; 2]>; 4],
    pub(crate) preview: Option<ColliderOutline2d>,
    query: Option<Colliders>,
}

impl Outlines {
    pub(crate) fn frame(
        &mut self,
        world: &mut World,
        selection: &[Entity],
        all: bool,
        view: Option<(f32, f32)>,
        preview: Option<(Entity, &Collider2d)>,
    ) {
        self.preview = None;
        for lines in &mut self.lines {
            lines.clear();
        }
        let Some((z, pixels_per_metre)) = view else {
            return;
        };
        if !all && selection.is_empty() && preview.is_none() {
            return;
        }
        engine_profiler::zone!("editor::collider2d");
        let query = all.then(|| self.query.get_or_insert_with(|| QueryState::new(world)));
        let replaced = preview.map(|(e, _)| e);
        let mut add = |e, collider: &Collider2d| {
            let Some(outline) = collider.world_outline(world, e) else {
                return;
            };
            if Some(e) == replaced {
                self.preview = Some(outline);
            }
            let batch = if collider.sensor {
                3
            } else {
                match world.get::<Body2d>(e).map(|body| body.motion) {
                    None | Some(Motion2d::Static) => 0,
                    Some(Motion2d::Dynamic) => 1,
                    Some(Motion2d::Kinematic) => 2,
                }
            };
            segments(&outline, z, pixels_per_metre, &mut self.lines[batch]);
        };
        if let Some(q) = query {
            for (e, collider) in q.iter_readonly(world) {
                if Some(e) != replaced {
                    add(e, collider);
                }
            }
        } else {
            for &e in selection {
                if Some(e) != replaced
                    && let Some(collider) = world.get::<Collider2d>(e)
                {
                    add(e, collider);
                }
            }
        }
        if let Some((e, collider)) = preview {
            add(e, collider);
        }
    }
}

fn segments(shape: &ColliderOutline2d, z: f32, pixels_per_metre: f32, lines: &mut Vec<[Vec3; 2]>) {
    let append = |a: Vec2, b: Vec2| [a.extend(z), b.extend(z)];
    let (a, b) = match shape.vertices() {
        &[a] => (a, a),
        &[a, b] => (a, b),
        corners => {
            for (i, &p) in corners.iter().enumerate() {
                lines.push(append(p, corners[(i + 1) % corners.len()]));
            }
            return;
        }
    };
    // Two semicircles joined at the tangents. Use more segments at large zooms
    // (chord error ~radius * pi² / (8 * steps²)), and close each arc exactly.
    let axis = (b - a).try_normalize().unwrap_or(Vec2::Y);
    let side = axis.perp() * shape.radius;
    let steps = ((shape.radius * pixels_per_metre).sqrt().ceil() as usize).clamp(4, 32) * 2;
    let turn = Mat2::from_angle(core::f32::consts::PI / steps as f32);
    for (from, to, start) in [(a, b, side), (b, a, -side)] {
        let mut delta = start;
        for i in 1..=steps {
            let next = if i == steps { -start } else { turn * delta };
            lines.push(append(from + delta, from + next));
            delta = next;
        }
        if from != to {
            lines.push(append(from - start, to - start));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Handle {
    Offset,
    Corner(Vec2),
    Radius(f32),
    Cap(f32),
    Point(usize),
}

/// Conversions between the authored local plane, the world XY plane and the
/// rigid body's axes. The latter stay perpendicular under a sheared parent.
#[derive(Clone, Copy)]
pub(crate) struct Placement {
    origin: Vec2,
    basis: Mat2,
    inverse: Mat2,
    x: Vec2,
    radius_scale: f32,
    cap_scale: f32,
}

impl Placement {
    pub(crate) fn new(affine: Affine3A) -> Option<Self> {
        let origin = Vec3::from(affine.translation).truncate();
        let x = Vec3::from(affine.matrix3.x_axis).truncate();
        let y = Vec3::from(affine.matrix3.y_axis).truncate();
        let basis = Mat2::from_cols(x, y);
        if !origin.is_finite() || !basis.is_finite() || basis.determinant().abs() <= 1e-8 {
            return None;
        }
        Some(Self {
            origin,
            basis,
            inverse: basis.inverse(),
            x: x.try_normalize()?,
            radius_scale: x.length().max(y.length()),
            cap_scale: y.length(),
        })
    }

    fn world(self, point: Vec2) -> Vec2 {
        self.origin + self.basis * point
    }

    pub(crate) fn local(self, point: Vec2) -> Vec2 {
        self.inverse * (point - self.origin)
    }
}

/// A drag previews the shape without touching the entity. Only a valid
/// release writes the component and the undo step.
struct Drag {
    handle: Handle,
    initial: Collider2d,
    preview: Collider2d,
    anchor: Vec2,
    cursor: Vec2,
    placement: Placement,
}

impl Drag {
    fn slide(&mut self, cursor: Vec2, snap: &Snapping, shift: bool, ctrl: bool) {
        let axis = |start: f32, delta: f32| {
            snap.snap(
                Quantity::Position,
                start as f64,
                f64::from(start + delta),
                shift,
                ctrl,
            ) as f32
        };
        let delta = cursor - self.cursor;
        let point = Vec2::new(axis(self.anchor.x, delta.x), axis(self.anchor.y, delta.y));
        let p = self.placement;
        let before = &self.initial;
        let after = &mut self.preview;
        let centre = p.world(before.offset);
        // Keep a click or an exact return to the start out of the undo stack.
        if point.abs_diff_eq(self.anchor, 1e-6) {
            after.clone_from(before);
            return;
        }
        match self.handle {
            Handle::Offset => after.offset = p.local(point),
            Handle::Corner(sign) => {
                let fixed = before.offset - sign * before.half_extents;
                after.half_extents =
                    ((p.local(point) - fixed) * sign * 0.5).max(Vec2::splat(0.001));
                after.offset = fixed + sign * after.half_extents;
            }
            Handle::Radius(sign) => {
                after.radius = ((point - centre).dot(p.x) * sign / p.radius_scale).max(0.001);
            }
            Handle::Cap(sign) => {
                let distance = (point - centre).dot(p.x.perp()) * sign;
                after.half_length =
                    ((distance - before.radius * p.radius_scale) / p.cap_scale).max(0.0);
            }
            Handle::Point(i) => {
                if let Some(v) = after.points.get_mut(i) {
                    *v = p.local(point) - before.offset;
                }
            }
        }
    }
}

pub(crate) struct Edit {
    pub(crate) entity: Entity,
    pub(crate) handles: Vec<(Handle, Vec2)>,
    pub(crate) hovered: Option<Handle>,
    drag: Option<Drag>,
}

impl Edit {
    pub(crate) fn new(entity: Entity) -> Self {
        Self {
            entity,
            handles: Vec::with_capacity(Collider2d::MAX_POINTS + 1),
            hovered: None,
            drag: None,
        }
    }

    pub(crate) fn preview(&self) -> Option<(Entity, &Collider2d)> {
        self.drag.as_ref().map(|d| (self.entity, &d.preview))
    }

    pub(crate) fn layout(&mut self, shape: &Collider2d, p: Placement, view: &ViewProj, z: f32) {
        let shape = self.drag.as_ref().map_or(shape, |d| &d.preview);
        self.handles.clear();
        let mut add = |handle: Handle, at: Vec2| {
            if let Some(screen) = view.screen(at.extend(z)).filter(|pt| pt.is_finite()) {
                self.handles.push((handle, screen));
            }
        };
        let centre = p.world(shape.offset);
        match shape.shape {
            ColliderShape2d::Box => {
                for sign in [
                    Vec2::ONE,
                    Vec2::new(-1.0, 1.0),
                    Vec2::NEG_ONE,
                    Vec2::new(1.0, -1.0),
                ] {
                    add(
                        Handle::Corner(sign),
                        p.world(shape.offset + sign * shape.half_extents),
                    );
                }
            }
            ColliderShape2d::Circle | ColliderShape2d::Capsule => {
                let r = shape.radius * p.radius_scale;
                for sign in [-1.0, 1.0] {
                    add(Handle::Radius(sign), centre + p.x * r * sign);
                    if shape.shape == ColliderShape2d::Capsule {
                        let top = shape.half_length * p.cap_scale + r;
                        add(Handle::Cap(sign), centre + p.x.perp() * top * sign);
                    }
                }
            }
            ColliderShape2d::Polygon => {
                for (i, &v) in shape.points.iter().take(Collider2d::MAX_POINTS).enumerate() {
                    add(Handle::Point(i), p.world(shape.offset + v));
                }
            }
        }
        add(Handle::Offset, centre);
    }

    pub(crate) fn hit(&self, at: Vec2, scale: f32) -> Option<Handle> {
        self.handles
            .iter()
            .map(|&(handle, point)| (handle, point.distance_squared(at)))
            .filter(|&(_, distance)| distance <= (8.0 * scale).powi(2))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(handle, _)| handle)
    }

    pub(crate) fn start(
        &mut self,
        collider: &Collider2d,
        placement: Placement,
        view: &ViewProj,
        cursor: Vec2,
    ) {
        if let Some(&(handle, anchor)) = self.handles.iter().find(|(h, _)| Some(*h) == self.hovered)
        {
            self.drag = Some(Drag {
                handle,
                initial: collider.clone(),
                preview: collider.clone(),
                anchor: view.ray(anchor).0.truncate(),
                cursor: view.ray(cursor).0.truncate(),
                placement,
            });
        }
    }

    pub(crate) fn slide(
        &mut self,
        view: &ViewProj,
        at: Vec2,
        snap: &Snapping,
        shift: bool,
        ctrl: bool,
    ) {
        if let Some(drag) = &mut self.drag {
            drag.slide(view.ray(at).0.truncate(), snap, shift, ctrl);
        }
    }

    pub(crate) fn cancel(&mut self) -> bool {
        self.drag.take().is_some()
    }

    pub(crate) fn finish(&mut self, current: &Collider2d) -> Option<Collider2d> {
        let drag = self.drag.take()?;
        (drag.initial == *current && drag.preview != *current).then_some(drag.preview)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_ecs::Transform;

    #[test]
    fn outlines_follow_selection_alt_c_and_disabled_parents() {
        let mut world = World::new();
        let a = world.spawn((Transform::IDENTITY, Collider2d::default()));
        let b = world.spawn((
            Transform::IDENTITY,
            Body2d::default(),
            Collider2d {
                shape: ColliderShape2d::Capsule,
                ..Default::default()
            },
        ));
        let c = world.spawn((
            Transform::IDENTITY,
            Collider2d {
                shape: ColliderShape2d::Circle,
                sensor: true,
                ..Default::default()
            },
        ));
        world.set_parent(c, Some(b)).unwrap();
        let mut outlines = Outlines::default();
        let view = Some((2.0, 64.0));
        outlines.frame(&mut world, &[a], false, view, None);
        assert!(outlines.query.is_none());
        assert_eq!(outlines.lines.each_ref().map(Vec::len), [4, 0, 0, 0]);
        outlines.frame(&mut world, &[a], true, view, None);
        assert_eq!(outlines.lines.each_ref().map(Vec::len), [4, 26, 0, 24]);
        for lines in outlines.lines.iter().filter(|l| !l.is_empty()) {
            for i in 0..lines.len() {
                assert_eq!(lines[i][0].z, 2.0);
                assert_eq!(lines[i][1], lines[(i + 1) % lines.len()][0]);
            }
        }
        world.insert(b, engine_runtime::Disabled::default());
        outlines.frame(&mut world, &[], true, view, None);
        assert_eq!(outlines.lines.each_ref().map(Vec::len), [4, 0, 0, 0]);
        outlines.frame(&mut world, &[a], true, None, None);
        assert!(outlines.lines.iter().all(Vec::is_empty));
    }
}
