//! 3D physics joint viewport gizmos and draggable anchor handles (E14.3 Stage 1 PR 3).
//!
//! Draws both anchors, the connector, and the allowed motion range for every [`JointKind`]
//! (`Hinge` rotation axis + limit arc sector, `Slider` rail + min/max stops, `Distance`
//! min/max span ticks, `Point` 3-ring pivot, `Fixed` orthogonal lock), tinted in error red
//! whenever the joint's diagnostic indicates an invalid configuration.
//!
//! Both anchors (`A` and `B`) expose draggable screen-space handles in the camera view
//! plane with the editor's snapping rules, Escape cancellation, and single-step Undo/Redo.
//! Dragging `B` while `auto_target_anchor` is `true` automatically clears
//! `auto_target_anchor` so both anchors are always directly editable.

use crate::gizmo::{ViewProj, hit_plane};
use crate::snap::{Quantity, Snapping};
use engine_app::{Joint, Joint2d, JointDiagnostic, JointKind, JointKind2d, JointTarget};
use engine_core::math::{Affine3A, Mat2, Quat, Vec2, Vec3};
use engine_ecs::{Entity, GlobalTransform, Transform, World};

/// How near the pointer takes a joint anchor handle, in logical pixels.
const REACH: f32 = 8.0;

/// Screen-space offset (logical pixels) separating Anchor B from Anchor A when both
/// anchors coincide in world space so both handles remain independently clickable.
const COINCIDENT_OFFSET: f32 = 14.0;

/// Which anchor handle of a [`Joint`] is hovered or dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JointAnchor {
    /// `Joint::anchor_a` (in `body_a`'s local space).
    A,
    /// `Joint::anchor_b` (in `body_b`'s local space, or world space when `target == World`).
    B,
}

/// Visual role of a line segment emitted by [`joint_lines`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JointLineKind {
    /// Primary joint geometry (anchors, connector, axis shaft).
    Primary,
    /// Allowed motion range (hinge limit sector, slider stop range, distance bounds).
    Limit,
    /// Invalid or broken joint diagnostic highlight.
    Error,
}

/// Resolved world-space geometry and diagnostic state of a [`Joint`] for overlay drawing
/// and handle dragging.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JointPreview {
    /// Anchor A in world space.
    pub(crate) world_a: Vec3,
    /// Anchor B in world space.
    pub(crate) world_b: Vec3,
    /// Unit primary axis in world space (`None` if degenerate).
    pub(crate) world_axis: Option<Vec3>,
    /// Unit zero-angle reference normal perpendicular to `world_axis`.
    pub(crate) world_normal: Option<Vec3>,
    /// `body_a`'s live world transform (`None` if `body_a` is missing).
    pub(crate) body_a_world: Option<Affine3A>,
    /// `body_b`'s live world transform (`None` for `World` target or missing `body_b`).
    pub(crate) body_b_world: Option<Affine3A>,
    /// Whether `anchor_a` can be dragged (requires a live `body_a`).
    pub(crate) can_drag_a: bool,
    /// Whether `anchor_b` can be dragged (`World` target or live `body_b`).
    pub(crate) can_drag_b: bool,
    /// True when this preview came from a 2D [`Joint2d`] (dragged in the XY plane).
    pub(crate) is_2d: bool,
    /// Static or live diagnostic status.
    pub(crate) diagnostic: JointDiagnostic,
}

fn entity_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    if entity == Entity::NULL || !world.contains(entity) {
        return None;
    }
    if let Some(gt) = world.get::<GlobalTransform>(entity) {
        return Some(gt.0);
    }
    world
        .get::<Transform>(entity)
        .map(|t| Affine3A::from_scale_rotation_translation(t.scale, t.rotation, t.translation))
}

/// Static edit-mode validation of `joint` (live Play mode uses `ScenePhysics::joint_diagnostic`
/// when available, which also verifies cooked/runtime physics bodies).
pub(crate) fn static_diagnostic(world: &World, joint: &Joint) -> JointDiagnostic {
    if !joint.enabled {
        return JointDiagnostic::Disabled;
    }
    if joint.body_a == Entity::NULL || !world.contains(joint.body_a) {
        return JointDiagnostic::MissingBodyA;
    }
    if joint.target == JointTarget::Body {
        if joint.body_b == Entity::NULL || !world.contains(joint.body_b) {
            return JointDiagnostic::MissingBodyB;
        }
        if joint.body_a == joint.body_b {
            return JointDiagnostic::SameBody;
        }
    }
    if !joint.anchor_a.is_finite()
        || !joint.anchor_b.is_finite()
        || !joint.spring_frequency.is_finite()
        || joint.spring_frequency < 0.0
        || !joint.spring_damping.is_finite()
        || joint.spring_damping < 0.0
    {
        return JointDiagnostic::InvalidParameters;
    }
    let scale_a = entity_affine(world, joint.body_a)
        .map_or(Vec3::ONE, |a| a.to_scale_rotation_translation().0);
    if matches!(joint.kind, JointKind::Hinge | JointKind::Slider) {
        let scaled_axis = joint.axis * scale_a;
        if !scaled_axis.is_finite() || scaled_axis.length_squared() < 1e-10 {
            return JointDiagnostic::DegenerateAxis;
        }
    }
    if joint.limits_enabled {
        if !joint.min_limit.is_finite() || !joint.max_limit.is_finite() {
            return JointDiagnostic::InvalidParameters;
        }
        match joint.kind {
            JointKind::Hinge => {
                let pi = core::f32::consts::PI;
                if joint.min_limit > joint.max_limit
                    || joint.min_limit < -pi - 1e-4
                    || joint.max_limit > pi + 1e-4
                {
                    return JointDiagnostic::InvalidParameters;
                }
            }
            JointKind::Slider => {
                if joint.min_limit > joint.max_limit {
                    return JointDiagnostic::InvalidParameters;
                }
            }
            JointKind::Distance => {
                if joint.min_limit >= 0.0
                    && joint.max_limit >= 0.0
                    && joint.min_limit > joint.max_limit
                {
                    return JointDiagnostic::InvalidParameters;
                }
            }
            JointKind::Fixed | JointKind::Point => {}
        }
    }
    JointDiagnostic::Active
}

/// Resolves world-space anchors, axis frame and diagnostic for `entity`'s [`Joint`].
pub(crate) fn preview(
    world: &World,
    entity: Entity,
    live_diagnostic: Option<JointDiagnostic>,
) -> Option<JointPreview> {
    let joint = *world.get::<Joint>(entity)?;
    let fallback_pos =
        entity_affine(world, entity).map_or(Vec3::ZERO, |a| Vec3::from(a.translation));
    let body_a_world = entity_affine(world, joint.body_a);
    let body_b_world = match joint.target {
        JointTarget::World => None,
        JointTarget::Body => entity_affine(world, joint.body_b),
    };

    let (world_a, scale_a, rot_a) = match body_a_world {
        Some(aff) => {
            let (scale, rot, pos) = aff.to_scale_rotation_translation();
            (pos + rot * (joint.anchor_a * scale), scale, rot)
        }
        None => (fallback_pos, Vec3::ONE, Quat::IDENTITY),
    };

    let world_b = if joint.kind != JointKind::Distance && joint.auto_target_anchor {
        world_a
    } else {
        match joint.target {
            JointTarget::World => joint.anchor_b,
            JointTarget::Body => match body_b_world {
                Some(aff) => {
                    let (scale, rot, pos) = aff.to_scale_rotation_translation();
                    pos + rot * (joint.anchor_b * scale)
                }
                None => world_a,
            },
        }
    };

    let scaled_axis = joint.axis * scale_a;
    let (world_axis, world_normal) =
        if scaled_axis.is_finite() && scaled_axis.length_squared() >= 1e-10 {
            let local_axis = scaled_axis.normalize();
            let local_normal = local_axis.any_orthonormal_vector();
            (
                Some((rot_a * local_axis).normalize()),
                Some((rot_a * local_normal).normalize()),
            )
        } else {
            (None, None)
        };

    let diagnostic = live_diagnostic.unwrap_or_else(|| static_diagnostic(world, &joint));

    Some(JointPreview {
        world_a,
        world_b,
        world_axis,
        world_normal,
        body_a_world,
        body_b_world,
        can_drag_a: body_a_world.is_some(),
        can_drag_b: joint.target == JointTarget::World || body_b_world.is_some(),
        is_2d: false,
        diagnostic,
    })
}

/// Static edit-mode validation of a 2D [`Joint2d`].
pub(crate) fn static_diagnostic_2d(world: &World, joint: &Joint2d) -> JointDiagnostic {
    if !joint.enabled {
        return JointDiagnostic::Disabled;
    }
    if joint.body_a == Entity::NULL || !world.contains(joint.body_a) {
        return JointDiagnostic::MissingBodyA;
    }
    if joint.target == JointTarget::Body {
        if joint.body_b == Entity::NULL || !world.contains(joint.body_b) {
            return JointDiagnostic::MissingBodyB;
        }
        if joint.body_a == joint.body_b {
            return JointDiagnostic::SameBody;
        }
    }
    if !joint.anchor_a.is_finite()
        || !joint.anchor_b.is_finite()
        || !joint.spring_frequency.is_finite()
        || joint.spring_frequency < 0.0
        || !joint.spring_damping.is_finite()
        || joint.spring_damping < 0.0
    {
        return JointDiagnostic::InvalidParameters;
    }
    if joint.kind == JointKind2d::Prismatic {
        let basis_a = entity_affine(world, joint.body_a).map_or(Mat2::IDENTITY, |a| {
            Mat2::from_cols(
                Vec3::from(a.matrix3.x_axis).truncate(),
                Vec3::from(a.matrix3.y_axis).truncate(),
            )
        });
        let world_axis = basis_a * joint.axis;
        if !world_axis.is_finite() || world_axis.length_squared() < 1e-10 {
            return JointDiagnostic::DegenerateAxis;
        }
    }
    if joint.limits_enabled {
        if !joint.min_limit.is_finite() || !joint.max_limit.is_finite() {
            return JointDiagnostic::InvalidParameters;
        }
        match joint.kind {
            JointKind2d::Revolute => {
                let pi = core::f32::consts::PI;
                if joint.min_limit > joint.max_limit
                    || joint.min_limit < -pi - 1e-4
                    || joint.max_limit > pi + 1e-4
                {
                    return JointDiagnostic::InvalidParameters;
                }
            }
            JointKind2d::Prismatic => {
                if joint.min_limit > joint.max_limit {
                    return JointDiagnostic::InvalidParameters;
                }
            }
            JointKind2d::Distance => {
                if joint.min_limit >= 0.0
                    && joint.max_limit >= 0.0
                    && joint.min_limit > joint.max_limit
                {
                    return JointDiagnostic::InvalidParameters;
                }
            }
            JointKind2d::Weld => {}
        }
    }
    JointDiagnostic::Active
}

/// Resolves XY world-space anchors, axis and diagnostic for `entity`'s [`Joint2d`].
pub(crate) fn preview_2d(
    world: &World,
    entity: Entity,
    live_diagnostic: Option<JointDiagnostic>,
) -> Option<JointPreview> {
    let joint = *world.get::<Joint2d>(entity)?;
    let fallback = entity_affine(world, entity).map_or(Vec3::ZERO, |a| Vec3::from(a.translation));
    let body_a_world = entity_affine(world, joint.body_a);
    let body_b_world = match joint.target {
        JointTarget::World => None,
        JointTarget::Body => entity_affine(world, joint.body_b),
    };
    let z = body_a_world.map_or(fallback.z, |a| a.translation.z);

    let place_2d = |aff: Affine3A, local: Vec2| -> Vec2 {
        let basis = Mat2::from_cols(
            Vec3::from(aff.matrix3.x_axis).truncate(),
            Vec3::from(aff.matrix3.y_axis).truncate(),
        );
        Vec3::from(aff.translation).truncate() + basis * local
    };

    let (world_a_2d, basis_a) = match body_a_world {
        Some(aff) => (
            place_2d(aff, joint.anchor_a),
            Mat2::from_cols(
                Vec3::from(aff.matrix3.x_axis).truncate(),
                Vec3::from(aff.matrix3.y_axis).truncate(),
            ),
        ),
        None => (fallback.truncate(), Mat2::IDENTITY),
    };
    let world_a = world_a_2d.extend(z);

    let world_b_2d = if joint.kind != JointKind2d::Distance && joint.auto_target_anchor {
        world_a_2d
    } else {
        match joint.target {
            JointTarget::World => joint.anchor_b,
            JointTarget::Body => {
                body_b_world.map_or(world_a_2d, |aff| place_2d(aff, joint.anchor_b))
            }
        }
    };
    let world_b = world_b_2d.extend(z);

    let (world_axis, world_normal) = match joint.kind {
        JointKind2d::Prismatic => {
            let v = basis_a * joint.axis;
            if v.is_finite() && v.length_squared() >= 1e-10 {
                let u = v.normalize();
                (Some(u.extend(0.0)), Some(u.perp().extend(0.0)))
            } else {
                (None, None)
            }
        }
        _ => {
            let x = basis_a.x_axis.try_normalize().unwrap_or(Vec2::X);
            (Some(Vec3::Z), Some(x.extend(0.0)))
        }
    };

    let diagnostic = live_diagnostic.unwrap_or_else(|| static_diagnostic_2d(world, &joint));

    Some(JointPreview {
        world_a,
        world_b,
        world_axis,
        world_normal,
        body_a_world,
        body_b_world,
        can_drag_a: body_a_world.is_some(),
        can_drag_b: joint.target == JointTarget::World || body_b_world.is_some(),
        is_2d: true,
        diagnostic,
    })
}

/// Resolves whichever joint component (`Joint` or `Joint2d`) `entity` has.
pub(crate) fn preview_any(
    world: &World,
    entity: Entity,
    live_diagnostic: Option<JointDiagnostic>,
) -> Option<JointPreview> {
    preview(world, entity, live_diagnostic).or_else(|| preview_2d(world, entity, live_diagnostic))
}

/// Emits 2D XY-plane viewport overlay line segments for `joint` at `p`.
pub(crate) fn joint2d_lines(
    p: &JointPreview,
    joint: &Joint2d,
    mut line: impl FnMut(Vec3, Vec3, JointLineKind),
) {
    let primary = if is_error(p.diagnostic) {
        JointLineKind::Error
    } else {
        JointLineKind::Primary
    };
    let limit_kind = if is_error(p.diagnostic) {
        JointLineKind::Error
    } else {
        JointLineKind::Limit
    };

    let mark = 0.14;
    let cross = |center: Vec3,
                 size: f32,
                 kind: JointLineKind,
                 emit: &mut dyn FnMut(Vec3, Vec3, JointLineKind)| {
        emit(center - Vec3::X * size, center + Vec3::X * size, kind);
        emit(center - Vec3::Y * size, center + Vec3::Y * size, kind);
    };
    cross(p.world_a, mark, primary, &mut line);
    if (p.world_b - p.world_a).length_squared() > 1e-6 {
        cross(p.world_b, mark * 0.85, primary, &mut line);
        line(p.world_a, p.world_b, primary);
    }

    match joint.kind {
        JointKind2d::Weld => {
            let s = 0.22;
            let corners = [
                Vec3::new(-s, -s, 0.0),
                Vec3::new(s, -s, 0.0),
                Vec3::new(s, s, 0.0),
                Vec3::new(-s, s, 0.0),
            ];
            for i in 0..4 {
                line(
                    p.world_a + corners[i],
                    p.world_a + corners[(i + 1) % 4],
                    primary,
                );
            }
            line(p.world_a + corners[0], p.world_a + corners[2], primary);
            line(p.world_a + corners[1], p.world_a + corners[3], primary);
        }
        JointKind2d::Revolute => {
            let ref_dir = p.world_normal.unwrap_or(Vec3::X);
            let perp = Vec3::new(-ref_dir.y, ref_dir.x, 0.0);
            let radius = 0.42;
            if joint.limits_enabled
                && joint.min_limit.is_finite()
                && joint.max_limit.is_finite()
                && joint.min_limit <= joint.max_limit
            {
                let lo = joint
                    .min_limit
                    .clamp(-core::f32::consts::PI, core::f32::consts::PI);
                let hi = joint
                    .max_limit
                    .clamp(-core::f32::consts::PI, core::f32::consts::PI);
                let dir_at = |a: f32| ref_dir * a.cos() + perp * a.sin();
                line(p.world_a, p.world_a + ref_dir * (radius * 0.7), primary);
                line(p.world_a, p.world_a + dir_at(lo) * radius, limit_kind);
                line(p.world_a, p.world_a + dir_at(hi) * radius, limit_kind);
                let span = (hi - lo).abs();
                let steps = ((span / core::f32::consts::TAU) * 32.0)
                    .ceil()
                    .clamp(4.0, 32.0) as usize;
                for i in 0..steps {
                    let t0 = lo + (hi - lo) * (i as f32 / steps as f32);
                    let t1 = lo + (hi - lo) * ((i + 1) as f32 / steps as f32);
                    line(
                        p.world_a + dir_at(t0) * radius,
                        p.world_a + dir_at(t1) * radius,
                        limit_kind,
                    );
                }
            } else {
                const N: usize = 24;
                for i in 0..N {
                    let a0 = core::f32::consts::TAU * (i as f32 / N as f32);
                    let a1 = core::f32::consts::TAU * ((i + 1) as f32 / N as f32);
                    line(
                        p.world_a + (ref_dir * a0.cos() + perp * a0.sin()) * radius,
                        p.world_a + (ref_dir * a1.cos() + perp * a1.sin()) * radius,
                        limit_kind,
                    );
                }
            }
        }
        JointKind2d::Prismatic => {
            let (Some(axis), Some(normal)) = (p.world_axis, p.world_normal) else {
                return;
            };
            let stop_size = 0.16;
            if joint.limits_enabled
                && joint.min_limit.is_finite()
                && joint.max_limit.is_finite()
                && joint.min_limit <= joint.max_limit
            {
                let p_min = p.world_a + axis * joint.min_limit;
                let p_max = p.world_a + axis * joint.max_limit;
                line(p_min, p_max, limit_kind);
                for end in [p_min, p_max] {
                    line(
                        end - normal * stop_size,
                        end + normal * stop_size,
                        limit_kind,
                    );
                }
            } else {
                let half = 0.75;
                let p_min = p.world_a - axis * half;
                let p_max = p.world_a + axis * half;
                line(p_min, p_max, limit_kind);
                line(p_max, p_max - axis * 0.14 + normal * 0.07, limit_kind);
                line(p_max, p_max - axis * 0.14 - normal * 0.07, limit_kind);
                line(p_min, p_min + axis * 0.14 + normal * 0.07, limit_kind);
                line(p_min, p_min + axis * 0.14 - normal * 0.07, limit_kind);
            }
        }
        JointKind2d::Distance => {
            let delta = p.world_b - p.world_a;
            let len = delta.length();
            let dir = if len > 1e-5 { delta / len } else { Vec3::X };
            let perp = Vec3::new(-dir.y, dir.x, 0.0);
            let tick = 0.14;
            if joint.limits_enabled && joint.min_limit.is_finite() && joint.max_limit.is_finite() {
                let d_min = if joint.min_limit < 0.0 {
                    len
                } else {
                    joint.min_limit
                };
                let d_max = if joint.max_limit < 0.0 {
                    len
                } else {
                    joint.max_limit
                };
                let q_min = p.world_a + dir * d_min;
                let q_max = p.world_a + dir * d_max;
                line(q_min, q_max, limit_kind);
                line(q_min - perp * tick, q_min + perp * tick, limit_kind);
                line(q_max - perp * tick, q_max + perp * tick, limit_kind);
            }
        }
    }
}

/// Whether `diagnostic` represents an error that should be highlighted in red.
pub(crate) fn is_error(diagnostic: JointDiagnostic) -> bool {
    !matches!(
        diagnostic,
        JointDiagnostic::Active | JointDiagnostic::Disabled
    )
}

/// Emits 3D viewport overlay line segments for `joint` at `p`.
pub(crate) fn joint_lines(
    p: &JointPreview,
    joint: &Joint,
    mut line: impl FnMut(Vec3, Vec3, JointLineKind),
) {
    let primary = if is_error(p.diagnostic) {
        JointLineKind::Error
    } else {
        JointLineKind::Primary
    };
    let limit_kind = if is_error(p.diagnostic) {
        JointLineKind::Error
    } else {
        JointLineKind::Limit
    };

    // Anchor cross markers at A and B.
    let mark = 0.14;
    let cross = |center: Vec3,
                 size: f32,
                 kind: JointLineKind,
                 emit: &mut dyn FnMut(Vec3, Vec3, JointLineKind)| {
        emit(center - Vec3::X * size, center + Vec3::X * size, kind);
        emit(center - Vec3::Y * size, center + Vec3::Y * size, kind);
        emit(center - Vec3::Z * size, center + Vec3::Z * size, kind);
    };
    cross(p.world_a, mark, primary, &mut line);
    if (p.world_b - p.world_a).length_squared() > 1e-6 {
        cross(p.world_b, mark * 0.85, primary, &mut line);
        line(p.world_a, p.world_b, primary);
    }

    match joint.kind {
        JointKind::Fixed => {
            // Compact orthogonal lock frame around anchor A.
            let s = 0.22;
            let corners = [
                Vec3::new(-s, -s, 0.0),
                Vec3::new(s, -s, 0.0),
                Vec3::new(s, s, 0.0),
                Vec3::new(-s, s, 0.0),
            ];
            for i in 0..4 {
                line(
                    p.world_a + corners[i],
                    p.world_a + corners[(i + 1) % 4],
                    primary,
                );
            }
        }
        JointKind::Point => {
            // Three orthogonal small rings depicting a 3-DOF ball pivot.
            let r = 0.25;
            let ring = |u: Vec3, v: Vec3, emit: &mut dyn FnMut(Vec3, Vec3, JointLineKind)| {
                const N: usize = 20;
                for i in 0..N {
                    let a0 = core::f32::consts::TAU * (i as f32 / N as f32);
                    let a1 = core::f32::consts::TAU * ((i + 1) as f32 / N as f32);
                    emit(
                        p.world_a + (u * a0.cos() + v * a0.sin()) * r,
                        p.world_a + (u * a1.cos() + v * a1.sin()) * r,
                        primary,
                    );
                }
            };
            ring(Vec3::X, Vec3::Y, &mut line);
            ring(Vec3::Y, Vec3::Z, &mut line);
            ring(Vec3::Z, Vec3::X, &mut line);
        }
        JointKind::Hinge => {
            let (Some(axis), Some(normal)) = (p.world_axis, p.world_normal) else {
                return;
            };
            let bitangent = axis.cross(normal).normalize_or_zero();
            // Rotation axis shaft with arrowhead.
            let shaft = 0.7;
            let tip = p.world_a + axis * shaft;
            line(p.world_a - axis * (shaft * 0.5), tip, primary);
            line(tip, tip - axis * 0.14 + normal * 0.07, primary);
            line(tip, tip - axis * 0.14 - normal * 0.07, primary);

            // Motion range arc sector (limits) or full 360° reference circle (unlimited).
            let radius = 0.45;
            if joint.limits_enabled
                && joint.min_limit.is_finite()
                && joint.max_limit.is_finite()
                && joint.min_limit <= joint.max_limit
            {
                let lo = joint
                    .min_limit
                    .clamp(-core::f32::consts::PI, core::f32::consts::PI);
                let hi = joint
                    .max_limit
                    .clamp(-core::f32::consts::PI, core::f32::consts::PI);
                let dir_at = |a: f32| normal * a.cos() + bitangent * a.sin();
                // 0-radian reference tick + boundary arms.
                line(p.world_a, p.world_a + normal * (radius * 0.7), primary);
                line(p.world_a, p.world_a + dir_at(lo) * radius, limit_kind);
                line(p.world_a, p.world_a + dir_at(hi) * radius, limit_kind);
                let span = (hi - lo).abs();
                let steps = ((span / core::f32::consts::TAU) * 32.0)
                    .ceil()
                    .clamp(4.0, 32.0) as usize;
                for i in 0..steps {
                    let t0 = lo + (hi - lo) * (i as f32 / steps as f32);
                    let t1 = lo + (hi - lo) * ((i + 1) as f32 / steps as f32);
                    line(
                        p.world_a + dir_at(t0) * radius,
                        p.world_a + dir_at(t1) * radius,
                        limit_kind,
                    );
                }
            } else {
                const N: usize = 24;
                for i in 0..N {
                    let a0 = core::f32::consts::TAU * (i as f32 / N as f32);
                    let a1 = core::f32::consts::TAU * ((i + 1) as f32 / N as f32);
                    line(
                        p.world_a + (normal * a0.cos() + bitangent * a0.sin()) * radius,
                        p.world_a + (normal * a1.cos() + bitangent * a1.sin()) * radius,
                        limit_kind,
                    );
                }
            }
        }
        JointKind::Slider => {
            let (Some(axis), Some(normal)) = (p.world_axis, p.world_normal) else {
                return;
            };
            let bitangent = axis.cross(normal).normalize_or_zero();
            let stop_size = 0.16;
            if joint.limits_enabled
                && joint.min_limit.is_finite()
                && joint.max_limit.is_finite()
                && joint.min_limit <= joint.max_limit
            {
                let p_min = p.world_a + axis * joint.min_limit;
                let p_max = p.world_a + axis * joint.max_limit;
                line(p_min, p_max, limit_kind);
                for end in [p_min, p_max] {
                    line(
                        end - normal * stop_size,
                        end + normal * stop_size,
                        limit_kind,
                    );
                    line(
                        end - bitangent * stop_size,
                        end + bitangent * stop_size,
                        limit_kind,
                    );
                }
            } else {
                // Unlimited rail indicator.
                let half = 0.75;
                let p_min = p.world_a - axis * half;
                let p_max = p.world_a + axis * half;
                line(p_min, p_max, limit_kind);
                line(p_max, p_max - axis * 0.14 + normal * 0.07, limit_kind);
                line(p_max, p_max - axis * 0.14 - normal * 0.07, limit_kind);
                line(p_min, p_min + axis * 0.14 + normal * 0.07, limit_kind);
                line(p_min, p_min + axis * 0.14 - normal * 0.07, limit_kind);
            }
        }
        JointKind::Distance => {
            let delta = p.world_b - p.world_a;
            let len = delta.length();
            let dir = if len > 1e-5 { delta / len } else { Vec3::X };
            let perp = dir.any_orthonormal_vector();
            let tick = 0.14;
            if joint.limits_enabled && joint.min_limit.is_finite() && joint.max_limit.is_finite() {
                let d_min = if joint.min_limit < 0.0 {
                    len
                } else {
                    joint.min_limit
                };
                let d_max = if joint.max_limit < 0.0 {
                    len
                } else {
                    joint.max_limit
                };
                let q_min = p.world_a + dir * d_min;
                let q_max = p.world_a + dir * d_max;
                line(q_min, q_max, limit_kind);
                line(q_min - perp * tick, q_min + perp * tick, limit_kind);
                line(q_max - perp * tick, q_max + perp * tick, limit_kind);
            }
        }
    }
}

/// Screen-space draggable anchor handles for the active [`Joint`] entity.
#[derive(Debug, Default)]
pub(crate) struct JointHandles {
    pub(crate) entity: Option<Entity>,
    pub(crate) at: Vec<(JointAnchor, Vec2)>,
}

impl JointHandles {
    /// Computes screen-space handle positions (physical pixels) for `entity`'s [`Joint`].
    pub(crate) fn layout(&mut self, view: &ViewProj, entity: Entity, p: &JointPreview, scale: f32) {
        self.at.clear();
        self.entity = Some(entity);
        let screen_a = p.can_drag_a.then(|| view.screen(p.world_a)).flatten();
        let mut screen_b = p.can_drag_b.then(|| view.screen(p.world_b)).flatten();
        if let (Some(a), Some(b)) = (screen_a, screen_b)
            && a.distance(b) < COINCIDENT_OFFSET * scale * 0.75
        {
            screen_b = Some(b + Vec2::new(COINCIDENT_OFFSET * scale, 0.0));
        }
        if let Some(a) = screen_a {
            self.at.push((JointAnchor::A, a));
        }
        if let Some(b) = screen_b {
            self.at.push((JointAnchor::B, b));
        }
    }

    /// Clears active handles.
    pub(crate) fn clear(&mut self) {
        self.at.clear();
        self.entity = None;
    }

    /// Anchor handle under `at` (physical pixels), nearest within reach.
    pub(crate) fn hit(&self, at: Vec2, scale: f32) -> Option<JointAnchor> {
        self.at
            .iter()
            .map(|&(anchor, pos)| (anchor, pos.distance(at)))
            .filter(|&(_, d)| d <= REACH * scale)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(anchor, _)| anchor)
    }
}

/// Active drag of one of a [`Joint`]'s anchor handles.
#[derive(Debug, Clone)]
pub(crate) struct JointDrag {
    pub(crate) entity: Entity,
    pub(crate) anchor: JointAnchor,
    /// Anchor position in world space when the drag began.
    start_world: Vec3,
    /// Camera-facing plane normal when the drag began.
    plane_normal: Vec3,
    /// Pointer's initial hit point on the drag plane (so dragging has zero jump on press).
    grab_hit: Vec3,
    /// Target body's world transform (`None` when dragging Anchor B in `World` target mode).
    body_world: Option<Affine3A>,
    /// Undo step merge key.
    pub(crate) merge: u64,
    pub(crate) is_2d: bool,
    pub(crate) cancelled: bool,
}

impl JointDrag {
    /// Starts dragging `anchor` of `entity`.
    pub(crate) fn start(
        view: &ViewProj,
        cursor: Vec2,
        entity: Entity,
        anchor: JointAnchor,
        p: &JointPreview,
        merge: u64,
    ) -> Self {
        let start_world = match anchor {
            JointAnchor::A => p.world_a,
            JointAnchor::B => p.world_b,
        };
        let plane_normal = if p.is_2d {
            Vec3::Z
        } else {
            view.forward.normalize_or(Vec3::Z)
        };
        let grab_hit =
            hit_plane(view.ray(cursor), start_world, plane_normal).unwrap_or(start_world);
        let body_world = match anchor {
            JointAnchor::A => p.body_a_world,
            JointAnchor::B => p.body_b_world,
        };
        Self {
            entity,
            anchor,
            start_world,
            plane_normal,
            grab_hit,
            body_world,
            merge,
            is_2d: p.is_2d,
            cancelled: false,
        }
    }

    /// Computes the new local (or world, for `World` target Anchor B) anchor vector at
    /// `cursor` (physical pixels), respecting snapping modifiers.
    pub(crate) fn new_anchor(
        &self,
        view: &ViewProj,
        cursor: Vec2,
        snapping: &Snapping,
        shift: bool,
        ctrl: bool,
    ) -> Option<Vec3> {
        let hit = hit_plane(view.ray(cursor), self.start_world, self.plane_normal)?;
        let delta = hit - self.grab_hit;
        let snap_axis = |start: f32, d: f32| {
            let snapped = snapping.snap(
                Quantity::Position,
                f64::from(start),
                f64::from(start + d),
                shift,
                ctrl,
            );
            (snapped as f32 * 1000.0).round() * 0.001
        };
        let target_world = Vec3::new(
            snap_axis(self.start_world.x, delta.x),
            snap_axis(self.start_world.y, delta.y),
            if self.is_2d {
                self.start_world.z
            } else {
                snap_axis(self.start_world.z, delta.z)
            },
        );
        let local = match self.body_world {
            Some(aff) if self.is_2d => {
                let basis = Mat2::from_cols(
                    Vec3::from(aff.matrix3.x_axis).truncate(),
                    Vec3::from(aff.matrix3.y_axis).truncate(),
                );
                if basis.determinant().abs() <= 1e-8 {
                    return None;
                }
                let origin = Vec3::from(aff.translation).truncate();
                (basis.inverse() * (target_world.truncate() - origin)).extend(0.0)
            }
            Some(aff) => {
                let (scale, rot, pos) = aff.to_scale_rotation_translation();
                let unrotated = rot.inverse() * (target_world - pos);
                let inv = |s: f32| if s.abs() > 1e-6 { 1.0 / s } else { 0.0 };
                Vec3::new(
                    unrotated.x * inv(scale.x),
                    unrotated.y * inv(scale.y),
                    unrotated.z * inv(scale.z),
                )
            }
            None => target_world,
        };
        local.is_finite().then_some(local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::OrbitCamera;

    #[test]
    fn preview_and_lines_cover_all_five_joint_kinds_and_errors() {
        let mut world = World::new();
        let a = world.spawn((
            Transform::from_xyz(0.0, 2.0, 0.0),
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 2.0, 0.0))),
        ));
        let b = world.spawn((
            Transform::from_xyz(2.0, 2.0, 0.0),
            GlobalTransform(Affine3A::from_translation(Vec3::new(2.0, 2.0, 0.0))),
        ));

        for kind in [
            JointKind::Fixed,
            JointKind::Point,
            JointKind::Hinge,
            JointKind::Distance,
            JointKind::Slider,
        ] {
            let e = world.spawn((Joint {
                kind,
                body_a: a,
                target: JointTarget::Body,
                body_b: b,
                anchor_a: Vec3::new(0.5, 0.0, 0.0),
                anchor_b: Vec3::new(-0.5, 0.0, 0.0),
                auto_target_anchor: false,
                axis: Vec3::Y,
                limits_enabled: true,
                min_limit: -0.5,
                max_limit: 1.0,
                ..Joint::default()
            },));
            let p = preview(&world, e, None).expect("preview");
            assert_eq!(p.diagnostic, JointDiagnostic::Active);
            let mut primary = 0;
            let mut limits = 0;
            joint_lines(&p, world.get::<Joint>(e).unwrap(), |_, _, k| match k {
                JointLineKind::Primary => primary += 1,
                JointLineKind::Limit => limits += 1,
                JointLineKind::Error => panic!("unexpected error line for {kind:?}"),
            });
            assert!(primary > 0, "{kind:?} should draw primary lines");
            if matches!(
                kind,
                JointKind::Hinge | JointKind::Slider | JointKind::Distance
            ) {
                assert!(limits > 0, "{kind:?} should draw motion range lines");
            }
        }

        // Missing body_b produces error diagnostic & error-tinted lines.
        let broken = world.spawn((Joint {
            kind: JointKind::Hinge,
            body_a: a,
            target: JointTarget::Body,
            body_b: Entity::NULL,
            ..Joint::default()
        },));
        let p = preview(&world, broken, None).expect("broken preview");
        assert_eq!(p.diagnostic, JointDiagnostic::MissingBodyB);
        let mut errors = 0;
        joint_lines(&p, world.get::<Joint>(broken).unwrap(), |_, _, k| {
            if k == JointLineKind::Error {
                errors += 1;
            }
        });
        assert!(errors > 0, "broken joint should draw error-colored lines");
    }

    #[test]
    fn both_anchors_are_exposed_and_draggable_even_when_coincident() {
        let mut world = World::new();
        let a = world.spawn((
            Transform::from_xyz(0.0, 0.0, 0.0),
            GlobalTransform(Affine3A::IDENTITY),
        ));
        let j = world.spawn((Joint::point_to_world(a, Vec3::ZERO),));
        let p = preview(&world, j, None).expect("preview");
        assert!(p.can_drag_a && p.can_drag_b);

        let camera = OrbitCamera {
            target: Vec3::ZERO,
            distance: 5.0,
            yaw: 0.0,
            pitch: 0.0,
            ..OrbitCamera::default()
        };
        let view = ViewProj::new(&camera, [0, 0, 800, 600]);
        let mut handles = JointHandles::default();
        handles.layout(&view, j, &p, 1.0);
        assert_eq!(handles.at.len(), 2, "both A and B handles must be laid out");
        let pos_a = handles.at[0].1;
        let pos_b = handles.at[1].1;
        assert!(
            pos_a.distance(pos_b) >= 10.0,
            "coincident anchors must separate on screen"
        );
        assert_eq!(handles.hit(pos_a, 1.0), Some(JointAnchor::A));
        assert_eq!(handles.hit(pos_b, 1.0), Some(JointAnchor::B));

        // Drag Anchor B to the right on screen -> moves in world +X.
        let drag = JointDrag::start(&view, pos_b, j, JointAnchor::B, &p, 1);
        let moved = drag
            .new_anchor(
                &view,
                pos_b + Vec2::new(80.0, 0.0),
                &Snapping::default(),
                false,
                false,
            )
            .expect("dragged");
        assert!(
            moved.x.abs() > 0.1,
            "dragging anchor B must move it: {moved}"
        );
    }

    #[test]
    fn preview_2d_and_lines_cover_all_four_kinds_and_xy_drag() {
        let mut world = World::new();
        let a = world.spawn((
            Transform::from_xyz(0.0, 1.0, 0.0),
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 1.0, 0.0))),
        ));
        let b = world.spawn((
            Transform::from_xyz(2.0, 1.0, 0.0),
            GlobalTransform(Affine3A::from_translation(Vec3::new(2.0, 1.0, 0.0))),
        ));

        for kind in [
            JointKind2d::Revolute,
            JointKind2d::Distance,
            JointKind2d::Weld,
            JointKind2d::Prismatic,
        ] {
            let e = world.spawn((Joint2d {
                kind,
                body_a: a,
                target: JointTarget::Body,
                body_b: b,
                anchor_a: Vec2::new(0.5, 0.0),
                anchor_b: Vec2::new(-0.5, 0.0),
                auto_target_anchor: false,
                axis: Vec2::X,
                limits_enabled: true,
                min_limit: -0.5,
                max_limit: 1.0,
                ..Joint2d::default()
            },));
            let p = preview_2d(&world, e, None).expect("2D preview");
            assert!(p.is_2d);
            assert_eq!(p.diagnostic, JointDiagnostic::Active);
            let mut count = 0;
            joint2d_lines(&p, world.get::<Joint2d>(e).unwrap(), |_, _, _| count += 1);
            assert!(count > 0, "expected 2D lines for {kind:?}");
        }

        // XY drag keeps z == 0.
        let j = world.spawn((Joint2d::revolute_to_world(a),));
        let p = preview_2d(&world, j, None).expect("2D preview");
        let camera = OrbitCamera {
            target: Vec3::new(0.0, 1.0, 0.0),
            distance: 5.0,
            yaw: 0.0,
            pitch: 0.0,
            ..OrbitCamera::default()
        };
        let view = ViewProj::new(&camera, [0, 0, 800, 600]);
        let mut handles = JointHandles::default();
        handles.layout(&view, j, &p, 1.0);
        assert_eq!(handles.at.len(), 2);
        let drag = JointDrag::start(&view, handles.at[1].1, j, JointAnchor::B, &p, 1);
        let moved = drag
            .new_anchor(
                &view,
                handles.at[1].1 + Vec2::new(60.0, -30.0),
                &Snapping::default(),
                false,
                false,
            )
            .expect("2D drag");
        assert_eq!(moved.z, 0.0, "2D anchor drag stays on XY plane");
        assert!(moved.x.abs() > 0.1);
    }
}
