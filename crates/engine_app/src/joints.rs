//! 3D physics joints as reflected ECS components (E14.3 Stage 1).
//!
//! A [`Joint`] connects `body_a` to `body_b` (or to the static world when
//! [`Joint::target`] is [`JointTarget::World`]). Multiple joints between the same pair of
//! bodies live on separate entities, independent of the `Transform` parent hierarchy.
//!
//! [`ScenePhysics::sync_joints`] maintains the corresponding Jolt constraints in
//! [`ConstraintSpace::Local`], computes automatic target anchors and reference frames on
//! initial binding from live simulation poses, persists those bound reference frames in
//! [`ScenePhysics::save`] / [`ScenePhysics::restore`] so reloading at non-zero angles or
//! offsets preserves the exact rest frame and limits, and detaches constraints before any
//! referenced body is destroyed.

use crate::AppError;
use crate::physics::ScenePhysics;
use engine_core::math::{Quat, Vec3};
use engine_ecs::{Changed, Entity, GlobalTransform, QueryState, Transform, Without, World};
use engine_physics::ecs::RigidBody;
use engine_physics::{
    BodyId, ConstraintDesc, ConstraintId, ConstraintKind, ConstraintSpace, PhysicsBackend,
    SpringSettings,
};
use engine_reflect::Reflect;
use engine_runtime::{ActivityEpoch, Inactive};
use engine_scene::SceneId;
use std::collections::HashSet;

/// Kind of 3D physics joint ([`Joint`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum JointKind {
    /// Locks all 6 relative degrees of freedom.
    #[default]
    Fixed,
    /// Ball-and-socket pivot (3 translational DOF locked, 3 rotational DOF free).
    Point,
    /// Revolute joint about a single axis (1 rotational DOF free).
    Hinge,
    /// Distance constraint keeping the two anchors within `[min_limit, max_limit]` metres.
    Distance,
    /// Prismatic joint sliding along a single axis (1 translational DOF free).
    Slider,
}

/// What the second end of a [`Joint`] attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum JointTarget {
    /// Attach `body_a` to another rigid-body entity `body_b`. A missing or deleted
    /// `body_b` disables the joint with [`JointDiagnostic::MissingBodyB`] rather than
    /// attaching `body_a` to the world.
    #[default]
    Body,
    /// Attach `body_a` directly to the static world (`body_b` is ignored).
    World,
}

/// Live binding status of a [`Joint`] entity reported by [`ScenePhysics::joint_diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JointDiagnostic {
    /// Constraint is live in the physics world.
    Active,
    /// `Joint::enabled` is `false` or the joint entity is `Inactive`.
    Disabled,
    /// `body_a` is null or despawned.
    MissingBodyA,
    /// `target == JointTarget::Body` and `body_b` is null or despawned.
    MissingBodyB,
    /// `target == JointTarget::Body` and `body_a == body_b`.
    SameBody,
    /// `body_a` is alive but has no 3D physics body (`RigidBody`, model collider, or blockout).
    BodyAHasNoPhysics,
    /// `body_b` is alive but has no 3D physics body.
    BodyBHasNoPhysics,
    /// `axis` (after applying `body_a`'s scale) is zero or non-finite.
    DegenerateAxis,
    /// Anchors, limits, or spring settings are invalid (non-finite, `min > max`, out of range).
    InvalidParameters,
}

impl JointDiagnostic {
    /// Human-readable one-line status for editor diagnostics and logs.
    pub const fn message(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Disabled => "Disabled",
            Self::MissingBodyA => "Body A is missing",
            Self::MissingBodyB => "Body B is missing (switch Target to World to anchor in space)",
            Self::SameBody => "Body A and Body B refer to the same entity",
            Self::BodyAHasNoPhysics => "Body A has no 3D physics body",
            Self::BodyBHasNoPhysics => "Body B has no 3D physics body",
            Self::DegenerateAxis => "Axis is zero or non-finite",
            Self::InvalidParameters => "Invalid anchor, limit, or spring parameters",
        }
    }
}

/// A 3D physics joint connecting [`Self::body_a`] to [`Self::body_b`] (or to the static
/// world when [`Self::target`] is [`JointTarget::World`]).
///
/// Multiple joints between the same bodies are created as separate entities with `Joint`
/// components. Binding does not depend on the `Transform` parent hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct Joint {
    /// Whether the joint is active.
    pub enabled: bool,
    /// Constraint type.
    pub kind: JointKind,
    /// First rigid-body entity.
    pub body_a: Entity,
    /// Whether the second end attaches to `body_b` or to the static world.
    pub target: JointTarget,
    /// Second rigid-body entity (used when `target == JointTarget::Body`).
    pub body_b: Entity,
    /// Anchor in `body_a`'s local space (multiplied by `body_a`'s world scale when bound).
    pub anchor_a: Vec3,
    /// Anchor in `body_b`'s local space (or world space when `target == JointTarget::World`).
    /// Used when `auto_target_anchor` is `false` or for [`JointKind::Distance`].
    pub anchor_b: Vec3,
    /// Automatically place `anchor_b` to coincide with `anchor_a` at initial binding
    /// (ignored for [`JointKind::Distance`], where both anchors are independent).
    pub auto_target_anchor: bool,
    /// Primary axis in `body_a`'s local space (rotation axis for `Hinge`, slide axis for
    /// `Slider`).
    pub axis: Vec3,
    /// Enable angular (`Hinge`) or linear (`Slider`) limits, or explicit `[min_limit,
    /// max_limit]` bounds on `Distance` (`false` on `Distance` locks the initial distance).
    pub limits_enabled: bool,
    /// Lower limit (`Hinge`: radians in `[-PI, PI]`; `Slider`: metres; `Distance`: minimum
    /// metres, `< 0` derives from initial anchor separation).
    pub min_limit: f32,
    /// Upper limit (`Hinge`: radians in `[-PI, PI]`; `Slider`: metres; `Distance`: maximum
    /// metres, `< 0` derives from initial anchor separation).
    pub max_limit: f32,
    /// Soft-limit spring frequency in Hz (`0.0` = hard limit).
    #[reflect(min = 0.0)]
    pub spring_frequency: f32,
    /// Soft-limit spring damping ratio (`0.0` = undamped, `1.0` = critically damped).
    #[reflect(min = 0.0)]
    pub spring_damping: f32,
    /// Whether `body_a` and `body_b` may collide with each other (`false` by default).
    pub collide_connected: bool,
}
engine_ecs::reflect_component!(Joint);

impl Default for Joint {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: JointKind::Fixed,
            body_a: Entity::NULL,
            target: JointTarget::Body,
            body_b: Entity::NULL,
            anchor_a: Vec3::ZERO,
            anchor_b: Vec3::ZERO,
            auto_target_anchor: true,
            axis: Vec3::Y,
            limits_enabled: false,
            min_limit: 0.0,
            max_limit: 0.0,
            spring_frequency: 0.0,
            spring_damping: 0.0,
            collide_connected: false,
        }
    }
}

impl Joint {
    /// Fixed joint locking `body_a` to `body_b`.
    pub fn fixed(body_a: Entity, body_b: Entity) -> Self {
        Self {
            kind: JointKind::Fixed,
            body_a,
            target: JointTarget::Body,
            body_b,
            ..Self::default()
        }
    }

    /// Fixed joint locking `body_a` to the static world.
    pub fn fixed_to_world(body_a: Entity) -> Self {
        Self {
            kind: JointKind::Fixed,
            body_a,
            target: JointTarget::World,
            ..Self::default()
        }
    }

    /// Ball-and-socket joint between `body_a` and `body_b` at `anchor_a` (auto-matching `b`).
    pub fn point(body_a: Entity, body_b: Entity, anchor_a: Vec3) -> Self {
        Self {
            kind: JointKind::Point,
            body_a,
            target: JointTarget::Body,
            body_b,
            anchor_a,
            ..Self::default()
        }
    }

    /// Ball-and-socket joint attaching `body_a` to the static world at `anchor_a`.
    pub fn point_to_world(body_a: Entity, anchor_a: Vec3) -> Self {
        Self {
            kind: JointKind::Point,
            body_a,
            target: JointTarget::World,
            anchor_a,
            ..Self::default()
        }
    }

    /// Revolute joint between `body_a` and `body_b` around `axis` through `anchor_a`.
    pub fn hinge(body_a: Entity, body_b: Entity, anchor_a: Vec3, axis: Vec3) -> Self {
        Self {
            kind: JointKind::Hinge,
            body_a,
            target: JointTarget::Body,
            body_b,
            anchor_a,
            axis,
            ..Self::default()
        }
    }

    /// Revolute joint attaching `body_a` to the static world around `axis` through `anchor_a`.
    pub fn hinge_to_world(body_a: Entity, anchor_a: Vec3, axis: Vec3) -> Self {
        Self {
            kind: JointKind::Hinge,
            body_a,
            target: JointTarget::World,
            anchor_a,
            axis,
            ..Self::default()
        }
    }

    /// Distance joint between `anchor_a` on `body_a` and `anchor_b` on `body_b`.
    pub fn distance(body_a: Entity, body_b: Entity, anchor_a: Vec3, anchor_b: Vec3) -> Self {
        Self {
            kind: JointKind::Distance,
            body_a,
            target: JointTarget::Body,
            body_b,
            anchor_a,
            anchor_b,
            auto_target_anchor: false,
            ..Self::default()
        }
    }

    /// Prismatic joint between `body_a` and `body_b` sliding along `axis`.
    pub fn slider(body_a: Entity, body_b: Entity, anchor_a: Vec3, axis: Vec3) -> Self {
        Self {
            kind: JointKind::Slider,
            body_a,
            target: JointTarget::Body,
            body_b,
            anchor_a,
            axis,
            ..Self::default()
        }
    }
}

/// Geometry signature that determines whether an existing [`BoundJointFrame`] can be
/// reused when only limits, spring, or `collide_connected` change.
#[derive(Debug, Clone, Copy, PartialEq)]
struct FrameSignature {
    kind: JointKind,
    anchor_a: Vec3,
    anchor_b: Vec3,
    auto_target_anchor: bool,
    axis: Vec3,
}

impl From<&Joint> for FrameSignature {
    fn from(j: &Joint) -> Self {
        Self {
            kind: j.kind,
            anchor_a: j.anchor_a,
            anchor_b: j.anchor_b,
            auto_target_anchor: j.auto_target_anchor,
            axis: j.axis,
        }
    }
}

/// Bound local-space reference frames (in each body's shape-origin space, already scaled;
/// or world space for `target == World`). Persisted in saves so reloading at a non-zero
/// angle or offset preserves the original 0° / 0 m rest frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BoundJointFrame {
    pub(crate) point_a: Vec3,
    pub(crate) point_b: Vec3,
    pub(crate) axis_a: Vec3,
    pub(crate) normal_a: Vec3,
    pub(crate) axis_b: Vec3,
    pub(crate) normal_b: Vec3,
    pub(crate) initial_distance: f32,
}

/// Serialized bound joint frame saved inside `PhysicsState` (ADR 0104, E14.3).
#[derive(Debug, Default, Clone, Copy, PartialEq, Reflect)]
#[reflect(name = "JointState")]
pub(crate) struct JointState {
    pub(crate) id_high: u64,
    pub(crate) id_low: u64,
    pub(crate) kind: JointKind,
    pub(crate) anchor_a: Vec3,
    pub(crate) anchor_b: Vec3,
    pub(crate) auto_target_anchor: bool,
    pub(crate) axis: Vec3,
    pub(crate) point_a: Vec3,
    pub(crate) point_b: Vec3,
    pub(crate) axis_a: Vec3,
    pub(crate) normal_a: Vec3,
    pub(crate) axis_b: Vec3,
    pub(crate) normal_b: Vec3,
    pub(crate) initial_distance: f32,
}

impl JointState {
    fn signature(&self) -> FrameSignature {
        FrameSignature {
            kind: self.kind,
            anchor_a: self.anchor_a,
            anchor_b: self.anchor_b,
            auto_target_anchor: self.auto_target_anchor,
            axis: self.axis,
        }
    }

    fn frame(&self) -> BoundJointFrame {
        BoundJointFrame {
            point_a: self.point_a,
            point_b: self.point_b,
            axis_a: self.axis_a,
            normal_a: self.normal_a,
            axis_b: self.axis_b,
            normal_b: self.normal_b,
            initial_distance: self.initial_distance,
        }
    }
}

/// A live Jolt constraint tracked by [`ScenePhysics`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActiveJoint {
    pub(crate) constraint: ConstraintId,
    pub(crate) joint: Joint,
    pub(crate) body_a_id: BodyId,
    pub(crate) body_b_id: Option<BodyId>,
    pub(crate) frame: BoundJointFrame,
}

type ChangedJoints = QueryState<(Entity, &'static Joint), (Changed<Joint>, Without<Inactive>)>;
type AllJoints = QueryState<(Entity, &'static Joint), Without<Inactive>>;

/// Incremental ECS tracking state for [`ScenePhysics::sync_joints`].
pub(crate) struct JointSync {
    changed: ChangedJoints,
    all: AllJoints,
    epochs: (u64, u64, u64),
    seen: Vec<(Entity, Joint)>,
    gone: Vec<Entity>,
    removed_bodies: Vec<Entity>,
    stale: Vec<Entity>,
    pending_retry: Vec<Entity>,
    active_set: HashSet<Entity>,
    off_buf: Vec<Entity>,
}

fn entity_scale(world: &World, entity: Entity) -> Vec3 {
    if let Some(gt) = world.get::<GlobalTransform>(entity) {
        let (scale, _, _) = gt.0.to_scale_rotation_translation();
        return scale;
    }
    world
        .get::<Transform>(entity)
        .map_or(Vec3::ONE, |t| t.scale)
}

fn compute_bound_frame(
    joint: &Joint,
    pos_a: Vec3,
    rot_a: Quat,
    scale_a: Vec3,
    pos_b: Vec3,
    rot_b: Quat,
    scale_b: Vec3,
) -> Result<BoundJointFrame, JointDiagnostic> {
    if !joint.anchor_a.is_finite() || !joint.anchor_b.is_finite() {
        return Err(JointDiagnostic::InvalidParameters);
    }
    let point_a = joint.anchor_a * scale_a;
    if !point_a.is_finite() {
        return Err(JointDiagnostic::InvalidParameters);
    }
    let world_a = pos_a + rot_a * point_a;
    let point_b = if joint.kind != JointKind::Distance && joint.auto_target_anchor {
        rot_b.inverse() * (world_a - pos_b)
    } else if joint.target == JointTarget::World {
        joint.anchor_b
    } else {
        joint.anchor_b * scale_b
    };
    if !point_b.is_finite() {
        return Err(JointDiagnostic::InvalidParameters);
    }
    let world_b = pos_b + rot_b * point_b;
    let initial_distance = (world_b - world_a).length();

    let (axis_a, normal_a, axis_b, normal_b) = match joint.kind {
        JointKind::Fixed => {
            let ax_a = Vec3::X;
            let n_a = Vec3::Y;
            let w_x = rot_a * ax_a;
            let w_y = rot_a * n_a;
            let inv_b = rot_b.inverse();
            let ax_b = (inv_b * w_x).normalize();
            let n_b = (inv_b * w_y).normalize();
            (ax_a, n_a, ax_b, n_b)
        }
        JointKind::Point | JointKind::Distance => (Vec3::X, Vec3::Y, Vec3::X, Vec3::Y),
        JointKind::Hinge | JointKind::Slider => {
            let scaled_axis = joint.axis * scale_a;
            if !scaled_axis.is_finite() || scaled_axis.length_squared() < 1e-10 {
                return Err(JointDiagnostic::DegenerateAxis);
            }
            let ax_a = scaled_axis.normalize();
            let n_a = ax_a.any_orthonormal_vector();
            let w_axis = rot_a * ax_a;
            let w_norm = rot_a * n_a;
            let inv_b = rot_b.inverse();
            let ax_b = (inv_b * w_axis).normalize();
            let n_b = (inv_b * w_norm).normalize();
            (ax_a, n_a, ax_b, n_b)
        }
    };

    Ok(BoundJointFrame {
        point_a,
        point_b,
        axis_a,
        normal_a,
        axis_b,
        normal_b,
        initial_distance,
    })
}

fn build_constraint_desc(
    joint: &Joint,
    body_a_id: BodyId,
    body_b_id: Option<BodyId>,
    frame: &BoundJointFrame,
) -> Result<ConstraintDesc, JointDiagnostic> {
    if !joint.spring_frequency.is_finite()
        || joint.spring_frequency < 0.0
        || !joint.spring_damping.is_finite()
        || joint.spring_damping < 0.0
    {
        return Err(JointDiagnostic::InvalidParameters);
    }
    let spring = SpringSettings::new(joint.spring_frequency, joint.spring_damping);
    let kind = match joint.kind {
        JointKind::Fixed => ConstraintKind::Fixed {
            anchor_a: frame.point_a,
            anchor_b: frame.point_b,
            axis_x_a: frame.axis_a,
            axis_y_a: frame.normal_a,
            axis_x_b: frame.axis_b,
            axis_y_b: frame.normal_b,
            auto_detect: false,
        },
        JointKind::Point => ConstraintKind::Point {
            anchor_a: frame.point_a,
            anchor_b: frame.point_b,
        },
        JointKind::Hinge => {
            let limits = if joint.limits_enabled {
                let pi = core::f32::consts::PI;
                if !joint.min_limit.is_finite()
                    || !joint.max_limit.is_finite()
                    || joint.min_limit > joint.max_limit
                    || joint.min_limit < -pi - 1e-4
                    || joint.max_limit > pi + 1e-4
                {
                    return Err(JointDiagnostic::InvalidParameters);
                }
                Some((joint.min_limit, joint.max_limit))
            } else {
                None
            };
            ConstraintKind::Hinge {
                anchor_a: frame.point_a,
                anchor_b: frame.point_b,
                axis_a: frame.axis_a,
                normal_a: frame.normal_a,
                axis_b: frame.axis_b,
                normal_b: frame.normal_b,
                limits,
                spring,
            }
        }
        JointKind::Distance => {
            let (min, max) = if !joint.limits_enabled {
                (frame.initial_distance, frame.initial_distance)
            } else {
                if !joint.min_limit.is_finite() || !joint.max_limit.is_finite() {
                    return Err(JointDiagnostic::InvalidParameters);
                }
                let d = frame.initial_distance;
                match (joint.min_limit < 0.0, joint.max_limit < 0.0) {
                    (true, true) => (d, d),
                    (true, false) => (d.min(joint.max_limit), joint.max_limit),
                    (false, true) => (joint.min_limit, d.max(joint.min_limit)),
                    (false, false) => {
                        if joint.min_limit > joint.max_limit {
                            return Err(JointDiagnostic::InvalidParameters);
                        }
                        (joint.min_limit, joint.max_limit)
                    }
                }
            };
            ConstraintKind::Distance {
                anchor_a: frame.point_a,
                anchor_b: frame.point_b,
                min,
                max,
                spring,
            }
        }
        JointKind::Slider => {
            let limits = if joint.limits_enabled {
                if !joint.min_limit.is_finite()
                    || !joint.max_limit.is_finite()
                    || joint.min_limit > joint.max_limit
                {
                    return Err(JointDiagnostic::InvalidParameters);
                }
                Some((joint.min_limit, joint.max_limit))
            } else {
                None
            };
            ConstraintKind::Slider {
                anchor_a: frame.point_a,
                anchor_b: frame.point_b,
                axis_a: frame.axis_a,
                normal_a: frame.normal_a,
                axis_b: frame.axis_b,
                normal_b: frame.normal_b,
                limits,
                spring,
            }
        }
    };
    Ok(ConstraintDesc {
        a: body_a_id,
        b: body_b_id,
        collide_connected: joint.collide_connected,
        space: ConstraintSpace::Local,
        kind,
    })
}

impl ScenePhysics {
    /// Resolves `entity`'s 3D physics body (`RigidBody`, static model collider, or blockout
    /// brush group), returning `None` if the entity is missing, inactive, or has no body.
    pub fn resolve_body(&self, world: &World, entity: Entity) -> Option<BodyId> {
        if entity == Entity::NULL
            || !world.contains(entity)
            || world.get::<Inactive>(entity).is_some()
        {
            return None;
        }
        if let Some(rb) = world.get::<RigidBody>(entity) {
            return Some(rb.body());
        }
        if let Some(body) = self.model_body(entity) {
            return Some(body);
        }
        self.blockout_body(entity)
    }

    /// Live Jolt constraint handle for `entity`, if its [`Joint`] is currently active.
    pub fn joint_constraint(&self, entity: Entity) -> Option<ConstraintId> {
        self.joints.get(&entity).map(|j| j.constraint)
    }

    /// Live diagnostic status of `entity`'s [`Joint`], as of the last [`Self::sync_joints`].
    pub fn joint_diagnostic(&self, entity: Entity) -> Option<JointDiagnostic> {
        self.joint_diagnostics.get(&entity).copied()
    }

    /// Number of currently active ECS-backed Jolt constraints.
    pub fn active_joints(&self) -> usize {
        self.joints.len()
    }

    /// Synchronizes all active [`Joint`] components in `world` with Jolt constraints.
    ///
    /// Runs incrementally with zero allocations and zero Jolt calls in steady state (and in
    /// scenes without joints). Call after body sync (`sync_blockout`, `sync_models`,
    /// `sync_triggers`) and before [`Self::step`]; [`Self::sync_scene`] invokes this
    /// automatically. Returns how many constraints were created or rebuilt.
    pub fn sync_joints(&mut self, world: &mut World) -> Result<usize, AppError> {
        engine_profiler::zone!("app::physics::sync_joints");
        let mut sync = match self.joint_sync.take() {
            Some(sync) => sync,
            None => {
                world.track_removals::<Joint>();
                world.track_removals::<RigidBody>();
                JointSync {
                    changed: QueryState::new(world),
                    all: QueryState::new(world),
                    epochs: (u64::MAX, u64::MAX, u64::MAX),
                    seen: Vec::new(),
                    gone: Vec::new(),
                    removed_bodies: Vec::new(),
                    stale: Vec::new(),
                    pending_retry: Vec::new(),
                    active_set: HashSet::new(),
                    off_buf: Vec::new(),
                }
            }
        };
        let made = self.sync_joints_with(&mut sync, world);
        self.joint_sync = Some(sync);
        made
    }

    fn sync_joints_with(
        &mut self,
        sync: &mut JointSync,
        world: &mut World,
    ) -> Result<usize, AppError> {
        // 1. Removed Joint components: destroy their constraints and clear diagnostics.
        sync.gone.clear();
        world.drain_removed::<Joint>(|e| sync.gone.push(e));
        for i in 0..sync.gone.len() {
            let e = sync.gone[i];
            if world.get::<Joint>(e).is_none() {
                if let Some(old) = self.joints.remove(&e) {
                    self.physics.destroy_constraint(old.constraint);
                }
                self.joint_diagnostics.remove(&e);
            }
        }

        // 2. Removed RigidBody components (outside ScenePhysics): detach dependent joints
        // immediately so constraints never outlive their bodies.
        sync.removed_bodies.clear();
        world.drain_removed::<RigidBody>(|e| sync.removed_bodies.push(e));
        let mut bodies_changed_externally = !sync.removed_bodies.is_empty();

        // 3. Check active joints for despawned / replaced bodies (O(active_joints), zero alloc).
        sync.stale.clear();
        if !self.joints.is_empty() {
            for (&joint_entity, active) in &self.joints {
                let cur_a = self.resolve_body(world, active.joint.body_a);
                let cur_b = match active.joint.target {
                    JointTarget::World => None,
                    JointTarget::Body => self.resolve_body(world, active.joint.body_b),
                };
                let b_mismatch = match active.joint.target {
                    JointTarget::World => active.body_b_id.is_some(),
                    JointTarget::Body => cur_b != active.body_b_id || cur_b.is_none(),
                };
                if cur_a != Some(active.body_a_id) || b_mismatch {
                    sync.stale.push(joint_entity);
                    bodies_changed_externally = true;
                }
            }
            for i in 0..sync.stale.len() {
                let e = sync.stale[i];
                if let Some(old) = self.joints.remove(&e) {
                    self.physics.destroy_constraint(old.constraint);
                }
            }
        }

        let epochs = (
            world.resource::<ActivityEpoch>().map_or(0, |a| a.0),
            world.resync_epoch(),
            self.body_epoch,
        );
        let full_rescan = epochs != sync.epochs;
        sync.seen.clear();
        if full_rescan {
            sync.epochs = epochs;
            sync.active_set.clear();
            for (e, j) in sync.all.iter_readonly(world) {
                sync.seen.push((e, *j));
                sync.active_set.insert(e);
            }
            sync.off_buf.clear();
            for &e in self.joints.keys() {
                if !sync.active_set.contains(&e) {
                    sync.off_buf.push(e);
                }
            }
            for i in 0..sync.off_buf.len() {
                let e = sync.off_buf[i];
                if let Some(old) = self.joints.remove(&e) {
                    self.physics.destroy_constraint(old.constraint);
                }
                if world.contains(e) && world.get::<Joint>(e).is_some() {
                    self.joint_diagnostics.insert(e, JointDiagnostic::Disabled);
                } else {
                    self.joint_diagnostics.remove(&e);
                }
            }
            sync.pending_retry.clear();
        } else {
            for (e, j) in sync.changed.iter_readonly(world) {
                sync.seen.push((e, *j));
            }
            // Re-evaluate joints whose body just went stale or was previously missing a body.
            if bodies_changed_externally {
                for i in 0..sync.stale.len() {
                    let e = sync.stale[i];
                    if let Some(&j) = world.get::<Joint>(e)
                        && world.get::<Inactive>(e).is_none()
                        && !sync.seen.iter().any(|&(se, _)| se == e)
                    {
                        sync.seen.push((e, j));
                    }
                }
            }
            if !sync.pending_retry.is_empty() {
                for i in 0..sync.pending_retry.len() {
                    let e = sync.pending_retry[i];
                    if let Some(&j) = world.get::<Joint>(e)
                        && world.get::<Inactive>(e).is_none()
                        && !sync.seen.iter().any(|&(se, _)| se == e)
                    {
                        sync.seen.push((e, j));
                    }
                }
                sync.pending_retry.clear();
            }
        }

        if sync.seen.is_empty() {
            return Ok(0);
        }

        let mut made = 0;
        for i in 0..sync.seen.len() {
            let (e, joint) = sync.seen[i];
            if !joint.enabled {
                if let Some(old) = self.joints.remove(&e) {
                    self.physics.destroy_constraint(old.constraint);
                }
                self.joint_diagnostics.insert(e, JointDiagnostic::Disabled);
                continue;
            }

            // Validate endpoints explicitly — missing body_b in Body mode NEVER falls back
            // to attaching to the world.
            let body_a_entity = joint.body_a;
            if body_a_entity == Entity::NULL || !world.contains(body_a_entity) {
                if let Some(old) = self.joints.remove(&e) {
                    self.physics.destroy_constraint(old.constraint);
                }
                self.joint_diagnostics
                    .insert(e, JointDiagnostic::MissingBodyA);
                continue;
            }
            if joint.target == JointTarget::Body {
                let body_b_entity = joint.body_b;
                if body_b_entity == Entity::NULL || !world.contains(body_b_entity) {
                    if let Some(old) = self.joints.remove(&e) {
                        self.physics.destroy_constraint(old.constraint);
                    }
                    self.joint_diagnostics
                        .insert(e, JointDiagnostic::MissingBodyB);
                    continue;
                }
                if body_a_entity == body_b_entity {
                    if let Some(old) = self.joints.remove(&e) {
                        self.physics.destroy_constraint(old.constraint);
                    }
                    self.joint_diagnostics.insert(e, JointDiagnostic::SameBody);
                    continue;
                }
            }

            let Some(body_a_id) = self.resolve_body(world, body_a_entity) else {
                if let Some(old) = self.joints.remove(&e) {
                    self.physics.destroy_constraint(old.constraint);
                }
                self.joint_diagnostics
                    .insert(e, JointDiagnostic::BodyAHasNoPhysics);
                sync.pending_retry.push(e);
                continue;
            };
            let body_b_id = match joint.target {
                JointTarget::World => None,
                JointTarget::Body => {
                    let Some(id) = self.resolve_body(world, joint.body_b) else {
                        if let Some(old) = self.joints.remove(&e) {
                            self.physics.destroy_constraint(old.constraint);
                        }
                        self.joint_diagnostics
                            .insert(e, JointDiagnostic::BodyBHasNoPhysics);
                        sync.pending_retry.push(e);
                        continue;
                    };
                    Some(id)
                }
            };

            // Fast no-op if already bound with identical parameters and bodies.
            if let Some(existing) = self.joints.get(&e)
                && existing.joint == joint
                && existing.body_a_id == body_a_id
                && existing.body_b_id == body_b_id
            {
                self.joint_diagnostics.insert(e, JointDiagnostic::Active);
                continue;
            }

            // Preserve existing bound reference frame when only limits/spring/collide_connected
            // changed on the same bodies, OR restore a saved frame from `ScenePhysics::restore`.
            let preserved_frame = self.joints.remove(&e).and_then(|old| {
                self.physics.destroy_constraint(old.constraint);
                let same_binding = old.body_a_id == body_a_id
                    && old.body_b_id == body_b_id
                    && FrameSignature::from(&old.joint) == FrameSignature::from(&joint);
                same_binding.then_some(old.frame)
            });

            let restored_frame = if preserved_frame.is_none()
                && let Some(scene_id) = world.get::<SceneId>(e)
                && let Some(saved) = self.restored_joint_frames.get(&scene_id.as_u128()).copied()
                && saved.signature() == FrameSignature::from(&joint)
            {
                self.restored_joint_frames.remove(&scene_id.as_u128());
                Some(saved.frame())
            } else {
                None
            };

            let frame = if let Some(f) = preserved_frame.or(restored_frame) {
                f
            } else {
                let Some((pos_a, rot_a)) = self.physics.transform(body_a_id) else {
                    self.joint_diagnostics
                        .insert(e, JointDiagnostic::BodyAHasNoPhysics);
                    sync.pending_retry.push(e);
                    continue;
                };
                let (pos_b, rot_b) = match body_b_id {
                    None => (Vec3::ZERO, Quat::IDENTITY),
                    Some(id) => {
                        let Some(tr) = self.physics.transform(id) else {
                            self.joint_diagnostics
                                .insert(e, JointDiagnostic::BodyBHasNoPhysics);
                            sync.pending_retry.push(e);
                            continue;
                        };
                        tr
                    }
                };
                let scale_a = entity_scale(world, body_a_entity);
                let scale_b = match joint.target {
                    JointTarget::World => Vec3::ONE,
                    JointTarget::Body => entity_scale(world, joint.body_b),
                };
                match compute_bound_frame(&joint, pos_a, rot_a, scale_a, pos_b, rot_b, scale_b) {
                    Ok(f) => f,
                    Err(diag) => {
                        self.joint_diagnostics.insert(e, diag);
                        continue;
                    }
                }
            };

            let desc = match build_constraint_desc(&joint, body_a_id, body_b_id, &frame) {
                Ok(d) => d,
                Err(diag) => {
                    self.joint_diagnostics.insert(e, diag);
                    continue;
                }
            };

            match self.physics.create_constraint(&desc) {
                Ok(constraint) => {
                    if self.sync.is_none()
                        && (world.get::<RigidBody>(body_a_entity).is_some()
                            || (joint.target == JointTarget::Body
                                && world.get::<RigidBody>(joint.body_b).is_some()))
                    {
                        self.sync = Some(engine_physics::ecs::PhysicsSync::new(world));
                    }
                    if self.saved.is_none() {
                        self.saved = Some(engine_ecs::QueryState::new(world));
                    }
                    self.joints.insert(
                        e,
                        ActiveJoint {
                            constraint,
                            joint,
                            body_a_id,
                            body_b_id,
                            frame,
                        },
                    );
                    self.joint_diagnostics.insert(e, JointDiagnostic::Active);
                    made += 1;
                }
                Err(engine_physics::PhysicsError::InvalidConstraint(_)) => {
                    self.joint_diagnostics
                        .insert(e, JointDiagnostic::InvalidParameters);
                }
                Err(err) => {
                    return Err(AppError::at("a physics joint")(err));
                }
            }
        }
        Ok(made)
    }

    /// Detaches any active constraints referencing `body` BEFORE `body` is destroyed in Jolt.
    /// Zero cost when the scene has no active joints.
    pub(crate) fn detach_joints_for_body(&mut self, body: BodyId) {
        self.body_epoch = self.body_epoch.wrapping_add(1);
        if self.joints.is_empty() {
            return;
        }
        let mut to_detach = Vec::new();
        for (&e, active) in &self.joints {
            if active.body_a_id == body || active.body_b_id == Some(body) {
                to_detach.push(e);
            }
        }
        for e in to_detach {
            if let Some(old) = self.joints.remove(&e) {
                self.physics.destroy_constraint(old.constraint);
                let diag = if old.body_a_id == body {
                    JointDiagnostic::BodyAHasNoPhysics
                } else {
                    JointDiagnostic::BodyBHasNoPhysics
                };
                self.joint_diagnostics.insert(e, diag);
            }
        }
    }

    /// Detaches all active constraints (e.g. before replacing bodies or restoring a save).
    pub(crate) fn clear_all_joints(&mut self) {
        self.body_epoch = self.body_epoch.wrapping_add(1);
        for (_, old) in self.joints.drain() {
            self.physics.destroy_constraint(old.constraint);
        }
        self.joint_diagnostics.clear();
    }

    /// Collects persisted bound frames for all active joints with a [`SceneId`] (for saves).
    pub(crate) fn collect_joint_states(&self, world: &World, out: &mut Vec<JointState>) {
        if self.joints.is_empty() {
            return;
        }
        for (&entity, active) in &self.joints {
            let Some(&id) = world.get::<SceneId>(entity) else {
                continue;
            };
            let v = id.as_u128();
            out.push(JointState {
                id_high: (v >> 64) as u64,
                id_low: v as u64,
                kind: active.joint.kind,
                anchor_a: active.joint.anchor_a,
                anchor_b: active.joint.anchor_b,
                auto_target_anchor: active.joint.auto_target_anchor,
                axis: active.joint.axis,
                point_a: active.frame.point_a,
                point_b: active.frame.point_b,
                axis_a: active.frame.axis_a,
                normal_a: active.frame.normal_a,
                axis_b: active.frame.axis_b,
                normal_b: active.frame.normal_b,
                initial_distance: active.frame.initial_distance,
            });
        }
    }

    /// Installs saved bound frames from a loaded save and clears live constraints so the
    /// next [`Self::sync_joints`] recreates them with their exact saved rest frames.
    pub(crate) fn install_restored_joint_states(&mut self, states: &[JointState]) {
        self.clear_all_joints();
        self.restored_joint_frames.clear();
        for &st in states {
            let key = (u128::from(st.id_high) << 64) | u128::from(st.id_low);
            self.restored_joint_frames.insert(key, st);
        }
    }
}
