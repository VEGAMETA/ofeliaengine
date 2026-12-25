//! 2D physics joints as reflected ECS components on Box2D v3.2.0 (E14.3 Stage 2).
//!
//! A [`Joint2d`] connects `body_a` to `body_b` (or to the static world when
//! [`Joint2d::target`] is [`JointTarget::World`]). Multiple joints between the same pair of
//! bodies live on separate entities, independent of the `Transform` parent hierarchy.
//!
//! [`ScenePhysics2d::sync_joints`] maintains the corresponding Box2D constraints, computes
//! automatic target anchors and zero-angle reference frames on initial binding from live
//! simulation poses, persists those bound reference frames in [`ScenePhysics2d::save`] /
//! [`ScenePhysics2d::restore`] so reloading at non-zero angles or offsets preserves the
//! exact rest frame and limits, and detaches constraints before any referenced body is
//! destroyed.

use crate::joints::{JointDiagnostic, JointTarget};
use engine_core::math::{Mat2, Vec2};
use engine_ecs::{Changed, Entity, QueryState, Without, World};
use engine_physics2d::{BodyId, Joint2dDesc, Joint2dId, Joint2dKind, Spring2d, World2d};
use engine_reflect::Reflect;
use engine_runtime::{ActivityEpoch, Disabled, Inactive};
use engine_scene::SceneId;
use std::collections::{HashMap, HashSet};

/// Kind of 2D physics joint ([`Joint2d`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum JointKind2d {
    /// Revolute hinge joint about a 2D point (1 rotational DOF free).
    #[default]
    Revolute,
    /// Distance constraint keeping the two anchors at a fixed length or within `[min_limit,
    /// max_limit]` metres.
    Distance,
    /// Rigidly welds two bodies together (optional compliance via `spring_frequency` /
    /// `spring_damping`).
    Weld,
    /// Prismatic slider along a local 2D axis (1 translational DOF free, rotation locked).
    Prismatic,
}

/// A 2D physics joint connecting [`Self::body_a`] to [`Self::body_b`] (or to the static
/// world when [`Self::target`] is [`JointTarget::World`]).
///
/// Multiple joints between the same bodies are created as separate entities with `Joint2d`
/// components. Binding does not depend on the `Transform` parent hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct Joint2d {
    /// Whether the joint is active.
    pub enabled: bool,
    /// Constraint type.
    pub kind: JointKind2d,
    /// First 2D rigid-body entity.
    pub body_a: Entity,
    /// Whether the second end attaches to `body_b` or to the static world.
    pub target: JointTarget,
    /// Second 2D rigid-body entity (used when `target == JointTarget::Body`).
    pub body_b: Entity,
    /// Anchor in `body_a`'s local XY space (transformed by `body_a`'s XY scale/basis).
    pub anchor_a: Vec2,
    /// Anchor in `body_b`'s local XY space (or world XY when `target == JointTarget::World`).
    /// Used when `auto_target_anchor` is `false` or for [`JointKind2d::Distance`].
    pub anchor_b: Vec2,
    /// Automatically place `anchor_b` to coincide with `anchor_a` at initial binding
    /// (ignored for [`JointKind2d::Distance`], where both anchors are independent).
    pub auto_target_anchor: bool,
    /// Slide axis in `body_a`'s local XY space (used by [`JointKind2d::Prismatic`]).
    pub axis: Vec2,
    /// Enable angular (`Revolute`), linear (`Prismatic`), or `[min_limit, max_limit]`
    /// bounds (`Distance`; `false` on `Distance` locks the initial distance).
    pub limits_enabled: bool,
    /// Lower limit (`Revolute`: radians in `[-PI, PI]`; `Prismatic`: metres; `Distance`:
    /// minimum metres, `< 0` derives from initial anchor separation).
    pub min_limit: f32,
    /// Upper limit (`Revolute`: radians in `[-PI, PI]`; `Prismatic`: metres; `Distance`:
    /// maximum metres, `< 0` derives from initial anchor separation).
    pub max_limit: f32,
    /// Soft-constraint spring frequency in Hz (`0.0` = rigid / hard).
    #[reflect(min = 0.0)]
    pub spring_frequency: f32,
    /// Soft-constraint spring damping ratio (`0.0` = undamped, `1.0` = critically damped).
    #[reflect(min = 0.0)]
    pub spring_damping: f32,
    /// Whether `body_a` and `body_b` collide with each other (default `false`).
    pub collide_connected: bool,
}

impl Default for Joint2d {
    fn default() -> Self {
        Self {
            enabled: true,
            kind: JointKind2d::Revolute,
            body_a: Entity::NULL,
            target: JointTarget::Body,
            body_b: Entity::NULL,
            anchor_a: Vec2::ZERO,
            anchor_b: Vec2::ZERO,
            auto_target_anchor: true,
            axis: Vec2::X,
            limits_enabled: false,
            min_limit: 0.0,
            max_limit: 0.0,
            spring_frequency: 0.0,
            spring_damping: 0.0,
            collide_connected: false,
        }
    }
}

impl Joint2d {
    /// Revolute hinge between `body_a` and `body_b`, auto-anchoring at `body_a`'s origin.
    pub fn revolute(body_a: Entity, body_b: Entity) -> Self {
        Self {
            kind: JointKind2d::Revolute,
            body_a,
            target: JointTarget::Body,
            body_b,
            ..Self::default()
        }
    }

    /// Revolute hinge anchoring `body_a` to the static world.
    pub fn revolute_to_world(body_a: Entity) -> Self {
        Self {
            kind: JointKind2d::Revolute,
            body_a,
            target: JointTarget::World,
            ..Self::default()
        }
    }

    /// Distance joint between `body_a` and `body_b` with independent local anchors.
    pub fn distance(body_a: Entity, body_b: Entity) -> Self {
        Self {
            kind: JointKind2d::Distance,
            body_a,
            target: JointTarget::Body,
            body_b,
            auto_target_anchor: false,
            ..Self::default()
        }
    }

    /// Weld joint locking `body_a` and `body_b` rigidly together.
    pub fn weld(body_a: Entity, body_b: Entity) -> Self {
        Self {
            kind: JointKind2d::Weld,
            body_a,
            target: JointTarget::Body,
            body_b,
            ..Self::default()
        }
    }

    /// Weld joint locking `body_a` to the static world.
    pub fn weld_to_world(body_a: Entity) -> Self {
        Self {
            kind: JointKind2d::Weld,
            body_a,
            target: JointTarget::World,
            ..Self::default()
        }
    }

    /// Prismatic slider between `body_a` and `body_b` along `axis` in `body_a`'s local space.
    pub fn prismatic(body_a: Entity, body_b: Entity, axis: Vec2) -> Self {
        Self {
            kind: JointKind2d::Prismatic,
            body_a,
            target: JointTarget::Body,
            body_b,
            axis,
            ..Self::default()
        }
    }

    /// Prismatic slider anchoring `body_a` to the static world along `axis`.
    pub fn prismatic_to_world(body_a: Entity, axis: Vec2) -> Self {
        Self {
            kind: JointKind2d::Prismatic,
            body_a,
            target: JointTarget::World,
            axis,
            ..Self::default()
        }
    }
}

engine_ecs::reflect_component!(Joint2d);

/// Bound local reference frames persisted across save/load so reloading at a non-zero
/// revolute angle or prismatic displacement keeps the exact original rest frame and limits.
#[derive(Debug, Clone, Copy, PartialEq, Default, Reflect)]
pub(crate) struct BoundJoint2dFrame {
    pub(crate) local_anchor_a: [f32; 2],
    pub(crate) local_angle_a: f32,
    pub(crate) local_anchor_b: [f32; 2],
    pub(crate) local_angle_b: f32,
    pub(crate) rest_length: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Reflect)]
pub(crate) struct SavedJoint2d {
    pub(crate) id_high: u64,
    pub(crate) id_low: u64,
    pub(crate) frame: BoundJoint2dFrame,
}

impl SavedJoint2d {
    fn key(self) -> u128 {
        (u128::from(self.id_high) << 64) | u128::from(self.id_low)
    }
}

#[derive(Clone, Copy)]
struct LiveJoint2d {
    id: Joint2dId,
    body_a: BodyId,
    body_b: Option<BodyId>,
    snapshot: Joint2d,
    frame: BoundJoint2dFrame,
}

type ChangedJoints2d =
    QueryState<(Entity, &'static Joint2d), (Changed<Joint2d>, Without<Inactive>)>;
type AllJoints2d = QueryState<(Entity, &'static Joint2d), Without<Inactive>>;

/// Incremental synchronizer for 2D [`Joint2d`] components inside [`crate::ScenePhysics2d`].
pub(crate) struct JointSync2d {
    changed: Option<ChangedJoints2d>,
    all: Option<AllJoints2d>,
    epochs: (u64, u64, u64),
    live: HashMap<Entity, LiveJoint2d>,
    diags: HashMap<Entity, JointDiagnostic>,
    restored_frames: HashMap<u128, BoundJoint2dFrame>,
    /// Entities whose bound body was destroyed/recreated and need rebinding on next sync.
    dirty: Vec<Entity>,
    /// Scratch buffers reused across ticks (zero steady-state allocations).
    gone: Vec<Entity>,
    pending: Vec<(Entity, Joint2d)>,
    seen: HashSet<Entity>,
    stale: Vec<Entity>,
}

impl JointSync2d {
    pub(crate) fn new() -> Self {
        Self {
            changed: None,
            all: None,
            epochs: (u64::MAX, u64::MAX, u64::MAX),
            live: HashMap::new(),
            diags: HashMap::new(),
            restored_frames: HashMap::new(),
            dirty: Vec::new(),
            gone: Vec::new(),
            pending: Vec::new(),
            seen: HashSet::new(),
            stale: Vec::new(),
        }
    }

    pub(crate) fn diagnostic(&self, entity: Entity) -> Option<JointDiagnostic> {
        self.diags.get(&entity).copied()
    }

    pub(crate) fn active_count(&self) -> usize {
        self.live.len()
    }

    /// Detaches any live 2D joint referencing `body` BEFORE `body` is destroyed in Box2D.
    pub(crate) fn detach_body(&mut self, backend: &mut World2d, body: BodyId) {
        if self.live.is_empty() {
            return;
        }
        self.stale.clear();
        for (&entity, live) in &self.live {
            if live.body_a == body || live.body_b == Some(body) {
                self.stale.push(entity);
            }
        }
        for i in 0..self.stale.len() {
            let entity = self.stale[i];
            if let Some(live) = self.live.remove(&entity) {
                let _ = backend.destroy_joint(live.id);
                self.dirty.push(entity);
            }
        }
    }

    /// Captures persisted bound frames for all live 2D joints with a [`SceneId`].
    pub(crate) fn save(&self, world: &World) -> Vec<SavedJoint2d> {
        let mut out = Vec::with_capacity(self.live.len());
        for (&entity, live) in &self.live {
            if let Some(&id) = world.get::<SceneId>(entity) {
                let v = id.as_u128();
                out.push(SavedJoint2d {
                    id_high: (v >> 64) as u64,
                    id_low: v as u64,
                    frame: live.frame,
                });
            }
        }
        out.sort_unstable_by_key(|s| (s.id_high, s.id_low));
        out
    }

    /// Destroys all live joints and seeds saved bound frames to be consumed on the next sync.
    pub(crate) fn restore(&mut self, backend: &mut World2d, saved: &[SavedJoint2d]) {
        for (_, live) in self.live.drain() {
            let _ = backend.destroy_joint(live.id);
        }
        self.diags.clear();
        self.dirty.clear();
        self.restored_frames.clear();
        for &s in saved {
            self.restored_frames.insert(s.key(), s.frame);
        }
        self.epochs = (u64::MAX, u64::MAX, u64::MAX);
    }

    /// Synchronizes all active [`Joint2d`] components against `backend`. Zero work and zero
    /// allocations in scenes without [`Joint2d`] components, and zero allocations in steady state.
    pub(crate) fn sync(
        &mut self,
        world: &mut World,
        backend: &mut World2d,
        body_epoch: u64,
        lookup_body: impl Fn(Entity) -> Option<(BodyId, Mat2)>,
    ) {
        if world.component_id::<Joint2d>().is_none()
            && self.live.is_empty()
            && self.diags.is_empty()
            && self.dirty.is_empty()
        {
            return;
        }
        engine_profiler::zone!("app::physics2d::sync_joints");

        if self.changed.is_none() {
            world.track_removals::<Joint2d>();
            self.changed = Some(QueryState::new(world));
            self.all = Some(QueryState::new(world));
        }

        // 1. Remove joints whose Joint2d component was removed or whose entity despawned.
        self.gone.clear();
        world.drain_removed::<Joint2d>(|e| self.gone.push(e));
        for i in 0..self.gone.len() {
            let e = self.gone[i];
            if world.get::<Joint2d>(e).is_none() {
                if let Some(old) = self.live.remove(&e) {
                    let _ = backend.destroy_joint(old.id);
                }
                self.diags.remove(&e);
            }
        }

        let epochs = (
            body_epoch,
            world.resource::<ActivityEpoch>().map_or(0, |a| a.0),
            world.resync_epoch(),
        );
        self.pending.clear();

        if epochs != self.epochs {
            self.epochs = epochs;
            self.dirty.clear();
            self.seen.clear();
            if let Some(all) = self.all.as_mut() {
                for (e, &joint) in all.iter_readonly(world) {
                    self.seen.insert(e);
                    self.pending.push((e, joint));
                }
            }
            // Detach joints that became Inactive or despawned without a removal event.
            self.stale.clear();
            for &e in self.live.keys() {
                if !self.seen.contains(&e) {
                    self.stale.push(e);
                }
            }
            for i in 0..self.stale.len() {
                let e = self.stale[i];
                if let Some(old) = self.live.remove(&e) {
                    let _ = backend.destroy_joint(old.id);
                }
                if world.contains(e) && world.get::<Joint2d>(e).is_some() {
                    self.diags.insert(e, JointDiagnostic::Disabled);
                } else {
                    self.diags.remove(&e);
                }
            }
            // Also prune diagnostics for despawned entities.
            self.stale.clear();
            for &e in self.diags.keys() {
                if !self.seen.contains(&e)
                    && (!world.contains(e) || world.get::<Joint2d>(e).is_none())
                {
                    self.stale.push(e);
                }
            }
            for i in 0..self.stale.len() {
                self.diags.remove(&self.stale[i]);
            }
            // Advance Changed query watermark so full-scan entities are not reprocessed next tick.
            if let Some(changed) = self.changed.as_mut() {
                for _ in changed.iter_readonly(world) {}
            }
        } else {
            // Fast path: only Changed<Joint2d> entities plus any explicitly dirty entities.
            if let Some(changed) = self.changed.as_mut() {
                for (e, &joint) in changed.iter_readonly(world) {
                    self.pending.push((e, joint));
                }
            }
            for i in 0..self.dirty.len() {
                let e = self.dirty[i];
                if world.get::<Inactive>(e).is_none()
                    && let Some(&joint) = world.get::<Joint2d>(e)
                {
                    self.pending.push((e, joint));
                }
            }
            self.dirty.clear();
        }

        if self.pending.is_empty() {
            return;
        }
        // Sort deterministically by entity so Box2D joint creation order is reproducible.
        self.pending.sort_unstable_by_key(|&(e, _)| e);

        for i in 0..self.pending.len() {
            let (e, joint) = self.pending[i];
            if i > 0 && self.pending[i - 1].0 == e {
                continue;
            }
            self.sync_one(world, backend, e, joint, &lookup_body);
        }
    }

    fn sync_one(
        &mut self,
        world: &World,
        backend: &mut World2d,
        e: Entity,
        joint: Joint2d,
        lookup_body: &impl Fn(Entity) -> Option<(BodyId, Mat2)>,
    ) {
        if !joint.enabled || world.get::<Disabled>(e).is_some() {
            if let Some(old) = self.live.remove(&e) {
                let _ = backend.destroy_joint(old.id);
            }
            self.diags.insert(e, JointDiagnostic::Disabled);
            return;
        }

        // Validate endpoints explicitly: missing body_b in Body mode NEVER falls back to World.
        if joint.body_a == Entity::NULL || !world.contains(joint.body_a) {
            self.fail(backend, e, JointDiagnostic::MissingBodyA);
            return;
        }
        if joint.target == JointTarget::Body {
            if joint.body_b == Entity::NULL || !world.contains(joint.body_b) {
                self.fail(backend, e, JointDiagnostic::MissingBodyB);
                return;
            }
            if joint.body_a == joint.body_b {
                self.fail(backend, e, JointDiagnostic::SameBody);
                return;
            }
        }

        let Some((body_a, basis_a)) = lookup_body(joint.body_a) else {
            self.fail(backend, e, JointDiagnostic::BodyAHasNoPhysics);
            return;
        };
        let body_b_info = match joint.target {
            JointTarget::World => None,
            JointTarget::Body => match lookup_body(joint.body_b) {
                Some(info) => Some(info),
                None => {
                    self.fail(backend, e, JointDiagnostic::BodyBHasNoPhysics);
                    return;
                }
            },
        };
        let body_b = body_b_info.map(|(id, _)| id);

        // If already bound with identical snapshot and live body handles, keep it untouched!
        if let Some(existing) = self.live.get(&e)
            && existing.body_a == body_a
            && existing.body_b == body_b
            && existing.snapshot == joint
            && backend.is_joint_valid(existing.id)
        {
            self.diags.insert(e, JointDiagnostic::Active);
            return;
        }

        // Changing limits, spring tuning or contact policy while in motion
        // must not move the hinge's zero angle or the slider's origin.
        let preserved = self.live.remove(&e).and_then(|old| {
            let _ = backend.destroy_joint(old.id);
            let prev = old.snapshot;
            (old.body_a == body_a
                && old.body_b == body_b
                && prev.kind == joint.kind
                && prev.target == joint.target
                && prev.anchor_a == joint.anchor_a
                && prev.anchor_b == joint.anchor_b
                && prev.auto_target_anchor == joint.auto_target_anchor
                && prev.axis == joint.axis)
                .then_some(old.frame)
        });
        let restored = preserved.or_else(|| {
            world
                .get::<SceneId>(e)
                .and_then(|id| self.restored_frames.remove(&id.as_u128()))
        });

        let (desc, frame) = match build_desc(backend, joint, body_a, basis_a, body_b_info, restored)
        {
            Ok(ok) => ok,
            Err(diag) => {
                self.diags.insert(e, diag);
                return;
            }
        };

        match backend.create_joint(&desc) {
            Ok(id) => {
                self.live.insert(
                    e,
                    LiveJoint2d {
                        id,
                        body_a,
                        body_b,
                        snapshot: joint,
                        frame,
                    },
                );
                self.diags.insert(e, JointDiagnostic::Active);
            }
            Err(_) => {
                self.diags.insert(e, JointDiagnostic::InvalidParameters);
            }
        }
    }

    fn fail(&mut self, backend: &mut World2d, e: Entity, diag: JointDiagnostic) {
        if let Some(old) = self.live.remove(&e) {
            let _ = backend.destroy_joint(old.id);
        }
        self.diags.insert(e, diag);
    }
}

fn build_desc(
    backend: &World2d,
    joint: Joint2d,
    body_a: BodyId,
    basis_a: Mat2,
    body_b_info: Option<(BodyId, Mat2)>,
    restored: Option<BoundJoint2dFrame>,
) -> Result<(Joint2dDesc, BoundJoint2dFrame), JointDiagnostic> {
    if !joint.anchor_a.is_finite()
        || !joint.anchor_b.is_finite()
        || !joint.spring_frequency.is_finite()
        || joint.spring_frequency < 0.0
        || !joint.spring_damping.is_finite()
        || joint.spring_damping < 0.0
    {
        return Err(JointDiagnostic::InvalidParameters);
    }

    let pose_a = backend
        .transform(body_a)
        .map_err(|_| JointDiagnostic::BodyAHasNoPhysics)?;
    let pose_b = match body_b_info {
        Some((id, _)) => Some(
            backend
                .transform(id)
                .map_err(|_| JointDiagnostic::BodyBHasNoPhysics)?,
        ),
        None => None,
    };

    let frame = if let Some(saved) = restored {
        saved
    } else {
        let local_anchor_a = basis_a * joint.anchor_a;
        let local_angle_a = if joint.kind == JointKind2d::Prismatic {
            let scaled_axis = basis_a * joint.axis;
            if !scaled_axis.is_finite() || scaled_axis.length_squared() < 1e-10 {
                return Err(JointDiagnostic::DegenerateAxis);
            }
            scaled_axis.y.atan2(scaled_axis.x)
        } else {
            0.0
        };
        let world_a = pose_a.position + Mat2::from_angle(pose_a.angle) * local_anchor_a;
        let world_angle_a = pose_a.angle + local_angle_a;

        let (local_anchor_b, local_angle_b, world_b) = match (body_b_info, pose_b) {
            (Some((_, basis_b)), Some(pb)) => {
                let anchor_b = if joint.kind != JointKind2d::Distance && joint.auto_target_anchor {
                    Mat2::from_angle(-pb.angle) * (world_a - pb.position)
                } else {
                    basis_b * joint.anchor_b
                };
                let wb = pb.position + Mat2::from_angle(pb.angle) * anchor_b;
                (anchor_b, world_angle_a - pb.angle, wb)
            }
            _ => {
                let anchor_b = if joint.kind != JointKind2d::Distance && joint.auto_target_anchor {
                    world_a
                } else {
                    joint.anchor_b
                };
                (anchor_b, world_angle_a, anchor_b)
            }
        };
        if !local_anchor_a.is_finite()
            || !local_anchor_b.is_finite()
            || !local_angle_a.is_finite()
            || !local_angle_b.is_finite()
        {
            return Err(JointDiagnostic::InvalidParameters);
        }
        let rest_length = world_a.distance(world_b).max(0.005);
        BoundJoint2dFrame {
            local_anchor_a: local_anchor_a.to_array(),
            local_angle_a,
            local_anchor_b: local_anchor_b.to_array(),
            local_angle_b,
            rest_length,
        }
    };

    let spring = Spring2d {
        hertz: joint.spring_frequency,
        damping_ratio: joint.spring_damping,
    };

    let kind = match joint.kind {
        JointKind2d::Revolute => {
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
            Joint2dKind::Revolute { limits, spring }
        }
        JointKind2d::Distance => {
            if joint.limits_enabled {
                if !joint.min_limit.is_finite() || !joint.max_limit.is_finite() {
                    return Err(JointDiagnostic::InvalidParameters);
                }
                let lo = if joint.min_limit < 0.0 {
                    frame.rest_length
                } else {
                    joint.min_limit
                };
                let hi = if joint.max_limit < 0.0 {
                    frame.rest_length
                } else {
                    joint.max_limit
                };
                if lo > hi {
                    return Err(JointDiagnostic::InvalidParameters);
                }
                Joint2dKind::Distance {
                    rest_length: frame.rest_length.clamp(lo, hi),
                    limits: Some((lo, hi)),
                    spring,
                }
            } else {
                Joint2dKind::Distance {
                    rest_length: frame.rest_length,
                    limits: None,
                    spring,
                }
            }
        }
        JointKind2d::Weld => Joint2dKind::Weld { spring },
        JointKind2d::Prismatic => {
            // Re-validate axis even when using a restored frame so degenerate edits report clearly.
            let scaled_axis = basis_a * joint.axis;
            if !scaled_axis.is_finite() || scaled_axis.length_squared() < 1e-10 {
                return Err(JointDiagnostic::DegenerateAxis);
            }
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
            Joint2dKind::Prismatic { limits, spring }
        }
    };

    let desc = Joint2dDesc {
        body_a,
        body_b: body_b_info.map(|(id, _)| id),
        local_anchor_a: Vec2::from_array(frame.local_anchor_a),
        local_angle_a: frame.local_angle_a,
        local_anchor_b: Vec2::from_array(frame.local_anchor_b),
        local_angle_b: frame.local_angle_b,
        collide_connected: joint.collide_connected,
        kind,
    };
    Ok((desc, frame))
}
