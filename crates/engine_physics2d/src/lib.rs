//! 2D physics on Box2D v3 (ADR 0028).
//!
//! A deliberately small layer: rigid bodies (static, kinematic, dynamic) with box, circle,
//! capsule and convex polygon colliders on up to 64 query layers, stepping, transforms, velocities,
//! kinematic targets, begin-contact events, ray and shape casts, overlaps and a capsule
//! character mover ([`Mover2d`], ADR 0066), plus sensor overlap events. Joints, chains,
//! save/restore and multithreading come when a game needs them.
//!
//! Box2D is vendored as C source (`third_party/box2d`, v3.2.0, MIT) and reached through
//! `csrc/shim.c`, a flat C API with integer ids and plain arguments, so the Rust side does
//! not mirror Box2D's structs.
//!
//! Box2D runs single-threaded on the calling thread here. Its results are identical for
//! the same binary and the same sequence of calls.
//!
//! ```
//! use engine_core::math::Vec2;
//! use engine_physics2d::{BodyKind, Material, Shape, World2d};
//!
//! let mut world = World2d::new(Vec2::new(0.0, -10.0));
//! let ground = world.create_body(BodyKind::Static, Vec2::ZERO, 0.0);
//! world.add_shape(ground, Shape::Box { half_extents: Vec2::new(50.0, 1.0) }, Material::default())?;
//! let crate_ = world.create_body(BodyKind::Dynamic, Vec2::new(0.0, 4.0), 0.0);
//! world.add_shape(crate_, Shape::Box { half_extents: Vec2::splat(0.5) }, Material::default())?;
//! for _ in 0..120 {
//!     world.step(1.0 / 60.0, 4);
//! }
//! let y = world.transform(crate_).unwrap().position.y;
//! assert!((y - 1.5).abs() < 0.02, "resting on the ground: {y}");
//! # Ok::<(), engine_physics2d::Physics2dError>(())
//! ```

mod ffi {
    unsafe extern "C" {
        pub(crate) fn e2d_world_create(gx: f32, gy: f32) -> u32;
        pub(crate) fn e2d_world_destroy(world: u32);
        pub(crate) fn e2d_world_step(world: u32, dt: f32, substeps: i32);
        pub(crate) fn e2d_world_awake_bodies(world: u32) -> i32;
        pub(crate) fn e2d_world_begin_contacts(world: u32, out: *mut u64, capacity: i32) -> i32;
        pub(crate) fn e2d_world_sensor_events(world: u32, out: *mut u64, capacity: i32) -> i32;
        pub(crate) fn e2d_body_create(world: u32, kind: i32, x: f32, y: f32, angle: f32) -> u64;
        pub(crate) fn e2d_body_destroy(body: u64);
        pub(crate) fn e2d_body_valid(body: u64) -> i32;
        pub(crate) fn e2d_body_add_box(
            body: u64,
            x: f32,
            y: f32,
            hx: f32,
            hy: f32,
            density: f32,
            friction: f32,
            restitution: f32,
            layer: i32,
            sensor: i32,
        ) -> u64;
        pub(crate) fn e2d_body_add_circle(
            body: u64,
            x: f32,
            y: f32,
            radius: f32,
            density: f32,
            friction: f32,
            restitution: f32,
            layer: i32,
            sensor: i32,
        ) -> u64;
        pub(crate) fn e2d_body_add_capsule(
            body: u64,
            x: f32,
            y: f32,
            half_length: f32,
            radius: f32,
            density: f32,
            friction: f32,
            restitution: f32,
            layer: i32,
            sensor: i32,
        ) -> u64;
        pub(crate) fn e2d_polygon_hull(xy: *mut f32, count: i32) -> i32;
        pub(crate) fn e2d_body_add_polygon(
            body: u64,
            xy: *const f32,
            count: i32,
            density: f32,
            friction: f32,
            restitution: f32,
            layer: i32,
            sensor: i32,
        ) -> u64;
        pub(crate) fn e2d_body_set_target(body: u64, x: f32, y: f32, angle: f32, dt: f32);
        pub(crate) fn e2d_cast_ray(
            world: u32,
            ox: f32,
            oy: f32,
            tx: f32,
            ty: f32,
            layers: u64,
            ignore: u64,
            closest: i32,
            hits: *mut f32,
            bodies: *mut u64,
            capacity: i32,
        ) -> i32;
        pub(crate) fn e2d_cast_shape(
            world: u32,
            kind: i32,
            a: f32,
            b: f32,
            x: f32,
            y: f32,
            angle: f32,
            tx: f32,
            ty: f32,
            layers: u64,
            ignore: u64,
            closest: i32,
            hits: *mut f32,
            bodies: *mut u64,
            capacity: i32,
        ) -> i32;
        pub(crate) fn e2d_overlap_shape(
            world: u32,
            kind: i32,
            a: f32,
            b: f32,
            x: f32,
            y: f32,
            angle: f32,
            layers: u64,
            ignore: u64,
            bodies: *mut u64,
            capacity: i32,
        ) -> i32;
        pub(crate) fn e2d_mover_move(
            world: u32,
            input: *const f32,
            layers: u64,
            out: *mut f32,
            ground_body: *mut u64,
        );
        pub(crate) fn e2d_body_transform(body: u64, out: *mut f32);
        pub(crate) fn e2d_body_set_transform(body: u64, x: f32, y: f32, angle: f32);
        pub(crate) fn e2d_body_velocity(body: u64, out: *mut f32);
        pub(crate) fn e2d_body_set_velocity(body: u64, vx: f32, vy: f32, angular: f32);
        pub(crate) fn e2d_joint_create_revolute(
            world: u32,
            body_a: u64,
            body_b: u64,
            ax: f32,
            ay: f32,
            angle_a: f32,
            bx: f32,
            by: f32,
            angle_b: f32,
            collide_connected: i32,
            enable_limit: i32,
            lower_angle: f32,
            upper_angle: f32,
            spring_hertz: f32,
            spring_damping: f32,
        ) -> u64;
        pub(crate) fn e2d_joint_create_distance(
            world: u32,
            body_a: u64,
            body_b: u64,
            ax: f32,
            ay: f32,
            bx: f32,
            by: f32,
            collide_connected: i32,
            rest_length: f32,
            enable_limit: i32,
            min_length: f32,
            max_length: f32,
            spring_hertz: f32,
            spring_damping: f32,
        ) -> u64;
        pub(crate) fn e2d_joint_create_weld(
            world: u32,
            body_a: u64,
            body_b: u64,
            ax: f32,
            ay: f32,
            angle_a: f32,
            bx: f32,
            by: f32,
            angle_b: f32,
            collide_connected: i32,
            spring_hertz: f32,
            spring_damping: f32,
        ) -> u64;
        pub(crate) fn e2d_joint_create_prismatic(
            world: u32,
            body_a: u64,
            body_b: u64,
            ax: f32,
            ay: f32,
            angle_a: f32,
            bx: f32,
            by: f32,
            angle_b: f32,
            collide_connected: i32,
            enable_limit: i32,
            lower_translation: f32,
            upper_translation: f32,
            spring_hertz: f32,
            spring_damping: f32,
        ) -> u64;
        pub(crate) fn e2d_joint_destroy(joint: u64);
        pub(crate) fn e2d_joint_valid(joint: u64) -> i32;
    }
}

use core::cell::RefCell;
use engine_core::math::Vec2;
use std::sync::Mutex;

/// Box2D keeps its worlds in a process-wide table that `b2CreateWorld` and
/// `b2DestroyWorld` change without locking; creating or destroying worlds on several
/// threads at once (parallel tests, editor previews) takes turns here. Stepping
/// different worlds concurrently is safe: each step touches only its own world.
/// The counter gives each Rust world a new identity even when Box2D reuses a slot.
static WORLDS: Mutex<u64> = Mutex::new(0);

/// How a body moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    /// Never moves (ground, walls).
    Static,
    /// Moved by setting its velocity; not affected by forces or collisions.
    Kinematic,
    /// Simulated.
    Dynamic,
}

/// A body handle. Stale handles (destroyed bodies) are detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BodyId {
    raw: u64,
    world: u64,
}

/// Identity of a shape in one world, retained in a sensor event after removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShapeId {
    raw: u64,
    world: u64,
}

/// A 2D joint handle. Stale handles (destroyed joints or joints detached when an
/// attached body was destroyed) are detected via Box2D's generational id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Joint2dId {
    raw: u64,
    world: u64,
}

/// Soft-constraint spring tuning for 2D joints (`hertz == 0.0` disables the spring).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Spring2d {
    /// Natural frequency in Hz (`0.0` = rigid / hard).
    pub hertz: f32,
    /// Non-dimensional damping ratio (`0.0` = undamped, `1.0` = critically damped).
    pub damping_ratio: f32,
}

/// Kind-specific parameters for [`Joint2dDesc`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Joint2dKind {
    /// Hinge joint about a shared 2D anchor point. Optional angular limits in radians
    /// (`[-0.99 * PI, 0.99 * PI]`) and rotational spring driving toward relative angle 0.
    Revolute {
        /// Optional `(lower, upper)` angle limits in radians.
        limits: Option<(f32, f32)>,
        /// Optional rotational spring toward 0 rad.
        spring: Spring2d,
    },
    /// Distance constraint between the two local anchors.
    Distance {
        /// Rest length in metres (`>= 0.0`, clamped to Box2D's linear slop minimum).
        rest_length: f32,
        /// Optional `(min_length, max_length)` distance bounds in metres.
        limits: Option<(f32, f32)>,
        /// Optional linear spring about `rest_length`.
        spring: Spring2d,
    },
    /// Rigidly welds two bodies together (optional linear/angular compliance via `spring`).
    Weld {
        /// Optional compliance spring (`hertz == 0.0` = maximum stiffness).
        spring: Spring2d,
    },
    /// Sliding joint along `local_angle_a`'s +X axis on `body_a`, locking relative rotation.
    Prismatic {
        /// Optional `(lower, upper)` translation limits in metres.
        limits: Option<(f32, f32)>,
        /// Optional linear spring toward 0 m along the slide axis.
        spring: Spring2d,
    },
}

/// Parameters for creating a 2D joint via [`World2d::create_joint`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Joint2dDesc {
    /// First body.
    pub body_a: BodyId,
    /// Second body, or `None` to anchor `body_a` to an internal static world ground body.
    pub body_b: Option<BodyId>,
    /// Anchor point in `body_a`'s local space (metres).
    pub local_anchor_a: Vec2,
    /// Reference frame angle in `body_a`'s local space (radians; +X is the slide axis for
    /// [`Joint2dKind::Prismatic`]).
    pub local_angle_a: f32,
    /// Anchor point in `body_b`'s local space (or world space when `body_b` is `None`).
    pub local_anchor_b: Vec2,
    /// Reference frame angle in `body_b`'s local space (or world angle when `body_b` is
    /// `None`). Zero relative rotation corresponds to `angle_a + local_angle_a == angle_b +
    /// local_angle_b`.
    pub local_angle_b: f32,
    /// Whether connected bodies collide with each other (default `false`).
    pub collide_connected: bool,
    /// Constraint type and parameters.
    pub kind: Joint2dKind,
}

/// The maximum number of points in a convex polygon collider.
pub const MAX_POLYGON_POINTS: usize = 8;

/// Computes the convex hull in place with the same welding as
/// [`World2d::add_polygon`]. Returns the boundary in order, or an empty slice
/// for an invalid point set. No world or heap storage is needed.
///
/// ```
/// use engine_core::math::Vec2;
/// use engine_physics2d::polygon_hull;
/// let mut corners = [Vec2::ONE, Vec2::X, Vec2::ZERO, Vec2::Y, Vec2::splat(0.5)];
/// assert_eq!(polygon_hull(&mut corners).len(), 4);
/// ```
pub fn polygon_hull(points: &mut [Vec2]) -> &[Vec2] {
    if !(3..=MAX_POLYGON_POINTS).contains(&points.len())
        || points.iter().any(|point| !point.is_finite())
    {
        return &[];
    }
    let mut xy = [0.0; 2 * MAX_POLYGON_POINTS];
    for (pair, point) in xy.chunks_exact_mut(2).zip(points.iter()) {
        pair.copy_from_slice(&point.to_array());
    }
    // SAFETY: the shim reads two floats per input and writes at most as many
    // pairs back into this fixed array. It retains no pointer.
    let count = unsafe { ffi::e2d_polygon_hull(xy.as_mut_ptr(), points.len() as i32) };
    let Some(hull) = points.get_mut(..count as usize) else {
        return &[];
    };
    for (p, pair) in hull.iter_mut().zip(xy.chunks_exact(2)) {
        *p = Vec2::new(pair[0], pair[1]);
    }
    hull
}

/// A collision shape, centred on the body's origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    /// An axis-aligned box in body space.
    Box {
        /// Half the width and height.
        half_extents: Vec2,
    },
    /// A circle.
    Circle {
        /// Radius.
        radius: f32,
    },
    /// A capsule along the body's y axis: a segment from `-half_length` to `half_length`
    /// with rounded ends of `radius`.
    Capsule {
        /// Half the length of the segment (without the caps).
        half_length: f32,
        /// Radius.
        radius: f32,
    },
}

impl Shape {
    /// The shim's kind and two parameters, if the dimensions are valid.
    fn raw(self) -> Option<(i32, f32, f32)> {
        let positive = |v: f32| v.is_finite() && v > 0.0;
        match self {
            Self::Circle { radius } if positive(radius) => Some((0, radius, 0.0)),
            Self::Box { half_extents: h } if positive(h.x) && positive(h.y) => Some((1, h.x, h.y)),
            Self::Capsule {
                half_length,
                radius,
            } if positive(radius) && half_length.is_finite() && half_length >= 0.0 => {
                Some((2, half_length, radius))
            }
            _ => None,
        }
    }
}

/// Which shapes a 2D query or mover sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryFilter2d {
    /// Bit `n` set: shapes on layer `n` ([`World2d::add_shape_on_layer`]) are included.
    pub layers: u64,
    /// A body to skip (the one casting).
    pub ignore: Option<BodyId>,
}

impl Default for QueryFilter2d {
    fn default() -> Self {
        Self {
            layers: u64::MAX,
            ignore: None,
        }
    }
}

/// A hit of a 2D ray or shape cast.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit2d {
    /// The body hit.
    pub body: BodyId,
    /// Fraction of the translation (`0..=1`) at the hit.
    pub fraction: f32,
    /// Hit point.
    pub point: Vec2,
    /// Surface normal at the hit.
    pub normal: Vec2,
}

/// A capsule character moved by game code (ADR 0066), after Box2D 3.1's mover: it slides
/// along what it hits, does not walk up slopes steeper than `max_slope`, detects the
/// ground and stays on it walking down slopes and steps. It is not a body: bodies do not
/// collide with it, and it does not push them. Plain data: copy it to save it for
/// rollback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mover2d {
    /// Position of the feet (the bottom of the capsule).
    pub position: Vec2,
    /// Velocity after the last move (what remained after sliding).
    pub velocity: Vec2,
    /// Total height of the capsule (at least `2 × radius`).
    pub height: f32,
    /// Radius of the capsule.
    pub radius: f32,
    /// Steepest walkable slope, in radians from horizontal.
    pub max_slope: f32,
    /// How far down it is pulled to stay on the ground (m); 0 turns it off.
    pub snap_to_ground: f32,
    /// What it collides with.
    pub filter: QueryFilter2d,
    /// Where it stands after the last move, if on walkable ground.
    pub ground: Option<Ground2d>,
}

/// The walkable ground under a [`Mover2d`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ground2d {
    /// The body it stands on.
    pub body: BodyId,
    /// Surface normal.
    pub normal: Vec2,
    /// Contact point.
    pub point: Vec2,
    /// Velocity of the ground at the contact point (moving platforms).
    pub velocity: Vec2,
}

impl Mover2d {
    /// A mover standing at `position`, `height` tall with `radius`, 50° slope limit, 0.3 m
    /// ground snap, colliding with every layer.
    pub fn new(position: Vec2, height: f32, radius: f32) -> Self {
        Self {
            position,
            velocity: Vec2::ZERO,
            height,
            radius,
            max_slope: 50f32.to_radians(),
            snap_to_ground: 0.3,
            filter: QueryFilter2d::default(),
            ground: None,
        }
    }
}

/// Surface and mass properties of a shape.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Material {
    /// Mass per square metre.
    pub density: f32,
    /// Coulomb friction (0: ice).
    pub friction: f32,
    /// Bounciness (0: no bounce, 1: elastic).
    pub restitution: f32,
}

impl Default for Material {
    fn default() -> Self {
        Self {
            density: 1.0,
            friction: 0.6,
            restitution: 0.0,
        }
    }
}

/// Position and rotation of a body.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Transform2d {
    /// World position of the body's origin.
    pub position: Vec2,
    /// Rotation in radians, counter-clockwise.
    pub angle: f32,
}

/// Linear and angular velocity of a body.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Velocity2d {
    /// Metres per second.
    pub linear: Vec2,
    /// Radians per second, counter-clockwise.
    pub angular: f32,
}

/// Two bodies started touching during the last step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContactBegin {
    /// First body.
    pub a: BodyId,
    /// Second body.
    pub b: BodyId,
}

/// A visitor started or stopped overlapping a sensor during the last step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorEvent {
    /// The sensor's shape.
    pub sensor: ShapeId,
    /// The visitor's shape.
    pub visitor: ShapeId,
    /// The sensor's body, when its shape still exists.
    pub sensor_body: Option<BodyId>,
    /// The visitor's body, when its shape still exists.
    pub visitor_body: Option<BodyId>,
    /// True for entry and false for exit.
    pub began: bool,
}

const SENSOR_WORDS: usize = 5;

/// Errors from the 2D world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Physics2dError {
    /// The body was destroyed (or never existed in this world).
    InvalidBody,
    /// The primitive dimensions or polygon geometry are invalid.
    InvalidShape,
    /// Layers are `0..64`.
    InvalidLayer,
    /// The joint handle was destroyed or its parameters are invalid (self-link,
    /// non-finite anchors/limits, `min > max`, negative spring/length).
    InvalidJoint,
}

impl core::fmt::Display for Physics2dError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidBody => write!(f, "the body does not exist"),
            Self::InvalidShape => write!(f, "invalid shape geometry"),
            Self::InvalidLayer => write!(f, "layers are 0..64"),
            Self::InvalidJoint => write!(f, "invalid 2D joint handle or parameters"),
        }
    }
}

impl std::error::Error for Physics2dError {}

/// Counts after the last 2D physics step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Physics2dStats {
    /// Live bodies in the world.
    pub bodies: u32,
    /// Bodies awake.
    pub awake_bodies: u32,
    /// Contact-begin pairs reported on the last step.
    pub contact_begins: u32,
    /// Sensor enter/exit events reported on the last step.
    pub sensor_events: u32,
}

/// A Box2D world.
pub struct World2d {
    id: u32,
    owner: u64,
    /// Live bodies created in this world (excludes the internal ground anchor body).
    body_count: u32,
    /// Lazy static shapeless body at `(0, 0)` used as `body_b` for world-anchored joints.
    ground_body: Option<u64>,
    /// Begin-contact pairs of the last step.
    contacts: Vec<ContactBegin>,
    /// Raw pairs from the shim (reused).
    raw: Vec<u64>,
    /// Sensor events for the last step and the shim's reusable buffer.
    sensors: Vec<SensorEvent>,
    sensor_raw: Vec<u64>,
    /// Reused query buffers: 5 floats and a body per hit.
    query_hits: RefCell<(Vec<f32>, Vec<u64>)>,
    /// Reused result of closest-hit queries.
    closest: RefCell<Vec<Hit2d>>,
}

// SAFETY: a world is only reached through `&mut self` or `&self` of this handle (Box2D
// state is per world); world creation and destruction, which touch Box2D's global table,
// are serialized by `WORLDS`.
unsafe impl Send for World2d {}

impl World2d {
    /// An empty world with the given gravity (metres per second squared; Box2D's
    /// default is (0, -10)).
    pub fn new(gravity: Vec2) -> Self {
        let mut worlds = WORLDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *worlds = worlds.wrapping_add(1);
        // SAFETY: plain creation; destroyed in `drop`.
        let id = unsafe { ffi::e2d_world_create(gravity.x, gravity.y) };
        Self {
            id,
            owner: *worlds,
            body_count: 0,
            ground_body: None,
            contacts: Vec::new(),
            raw: Vec::new(),
            sensors: Vec::new(),
            sensor_raw: Vec::new(),
            query_hits: RefCell::new((Vec::new(), Vec::new())),
            closest: RefCell::new(Vec::with_capacity(1)),
        }
    }

    /// Creates a body at `position`, rotated by `angle` radians. Add shapes to give it
    /// mass and collision.
    pub fn create_body(&mut self, kind: BodyKind, position: Vec2, angle: f32) -> BodyId {
        let kind = match kind {
            BodyKind::Static => 0,
            BodyKind::Kinematic => 1,
            BodyKind::Dynamic => 2,
        };
        // SAFETY: the world is alive.
        let raw = unsafe { ffi::e2d_body_create(self.id, kind, position.x, position.y, angle) };
        self.body_count += 1;
        self.body_id(raw)
    }

    fn body_id(&self, raw: u64) -> BodyId {
        BodyId {
            raw,
            world: self.owner,
        }
    }

    fn ignored_body(&self, filter: QueryFilter2d) -> u64 {
        filter
            .ignore
            .filter(|body| body.world == self.owner)
            .map_or(0, |body| body.raw)
    }

    fn check(&self, body: BodyId) -> Result<u64, Physics2dError> {
        if body.world != self.owner {
            return Err(Physics2dError::InvalidBody);
        }
        // SAFETY: the handle belongs to this world. Box2D checks the body generation.
        if unsafe { ffi::e2d_body_valid(body.raw) } != 0 {
            Ok(body.raw)
        } else {
            Err(Physics2dError::InvalidBody)
        }
    }

    /// Destroys a body and its shapes (and any Box2D joints attached to it).
    pub fn destroy_body(&mut self, body: BodyId) -> Result<(), Physics2dError> {
        let raw = self.check(body)?;
        // SAFETY: the body is valid.
        unsafe { ffi::e2d_body_destroy(raw) };
        self.body_count = self.body_count.saturating_sub(1);
        Ok(())
    }

    fn ensure_ground_body(&mut self) -> u64 {
        if let Some(raw) = self.ground_body {
            return raw;
        }
        // SAFETY: the world is alive; creates a static body with no shapes at origin.
        let raw = unsafe { ffi::e2d_body_create(self.id, 0, 0.0, 0.0, 0.0) };
        self.ground_body = Some(raw);
        raw
    }

    /// Creates a 2D joint connecting `desc.body_a` to `desc.body_b` (or to an internal
    /// static world anchor body when `desc.body_b` is `None`).
    ///
    /// # Errors
    ///
    /// Returns [`Physics2dError::InvalidBody`] if either body is invalid, or
    /// [`Physics2dError::InvalidJoint`] if `body_a == body_b` or any anchor, angle,
    /// limit, or spring parameter is non-finite or out of range.
    pub fn create_joint(&mut self, desc: &Joint2dDesc) -> Result<Joint2dId, Physics2dError> {
        let raw_a = self.check(desc.body_a)?;
        if !desc.local_anchor_a.is_finite()
            || !desc.local_anchor_b.is_finite()
            || !desc.local_angle_a.is_finite()
            || !desc.local_angle_b.is_finite()
        {
            return Err(Physics2dError::InvalidJoint);
        }
        let raw_b = match desc.body_b {
            Some(b) => {
                if b == desc.body_a {
                    return Err(Physics2dError::InvalidJoint);
                }
                self.check(b)?
            }
            None => self.ensure_ground_body(),
        };
        let valid_spring = |s: Spring2d| {
            s.hertz.is_finite()
                && s.hertz >= 0.0
                && s.damping_ratio.is_finite()
                && s.damping_ratio >= 0.0
        };
        let collide = i32::from(desc.collide_connected);
        let raw = match desc.kind {
            Joint2dKind::Revolute { limits, spring } => {
                if !valid_spring(spring) {
                    return Err(Physics2dError::InvalidJoint);
                }
                let (enable_limit, lo, hi) = match limits {
                    Some((lo, hi)) => {
                        let max_angle = core::f32::consts::PI + 1e-4;
                        if !lo.is_finite()
                            || !hi.is_finite()
                            || lo > hi
                            || lo < -max_angle
                            || hi > max_angle
                        {
                            return Err(Physics2dError::InvalidJoint);
                        }
                        // Box2D clamps revolute limits to [-0.99*PI, 0.99*PI].
                        let cap = 0.99 * core::f32::consts::PI;
                        (1, lo.clamp(-cap, cap), hi.clamp(-cap, cap))
                    }
                    None => (0, 0.0, 0.0),
                };
                // SAFETY: world and both bodies are validated above.
                unsafe {
                    ffi::e2d_joint_create_revolute(
                        self.id,
                        raw_a,
                        raw_b,
                        desc.local_anchor_a.x,
                        desc.local_anchor_a.y,
                        desc.local_angle_a,
                        desc.local_anchor_b.x,
                        desc.local_anchor_b.y,
                        desc.local_angle_b,
                        collide,
                        enable_limit,
                        lo,
                        hi,
                        spring.hertz,
                        spring.damping_ratio,
                    )
                }
            }
            Joint2dKind::Distance {
                rest_length,
                limits,
                spring,
            } => {
                if !rest_length.is_finite() || rest_length < 0.0 || !valid_spring(spring) {
                    return Err(Physics2dError::InvalidJoint);
                }
                // Box2D requires strictly positive distance length (>= B2_LINEAR_SLOP = 0.005).
                let min_slop = 0.005_f32;
                let (enable_limit, lo, hi, rest) = match limits {
                    Some((lo, hi)) => {
                        if !lo.is_finite() || !hi.is_finite() || lo < 0.0 || lo > hi {
                            return Err(Physics2dError::InvalidJoint);
                        }
                        let lo = lo.max(min_slop);
                        let hi = hi.max(lo);
                        let rest = rest_length.max(min_slop).clamp(lo, hi);
                        (1, lo, hi, rest)
                    }
                    None => (
                        0,
                        min_slop,
                        rest_length.max(min_slop),
                        rest_length.max(min_slop),
                    ),
                };
                // SAFETY: world and both bodies are validated above.
                unsafe {
                    ffi::e2d_joint_create_distance(
                        self.id,
                        raw_a,
                        raw_b,
                        desc.local_anchor_a.x,
                        desc.local_anchor_a.y,
                        desc.local_anchor_b.x,
                        desc.local_anchor_b.y,
                        collide,
                        rest,
                        enable_limit,
                        lo,
                        hi,
                        spring.hertz,
                        spring.damping_ratio,
                    )
                }
            }
            Joint2dKind::Weld { spring } => {
                if !valid_spring(spring) {
                    return Err(Physics2dError::InvalidJoint);
                }
                // SAFETY: world and both bodies are validated above.
                unsafe {
                    ffi::e2d_joint_create_weld(
                        self.id,
                        raw_a,
                        raw_b,
                        desc.local_anchor_a.x,
                        desc.local_anchor_a.y,
                        desc.local_angle_a,
                        desc.local_anchor_b.x,
                        desc.local_anchor_b.y,
                        desc.local_angle_b,
                        collide,
                        spring.hertz,
                        spring.damping_ratio,
                    )
                }
            }
            Joint2dKind::Prismatic { limits, spring } => {
                if !valid_spring(spring) {
                    return Err(Physics2dError::InvalidJoint);
                }
                let (enable_limit, lo, hi) = match limits {
                    Some((lo, hi)) => {
                        if !lo.is_finite() || !hi.is_finite() || lo > hi {
                            return Err(Physics2dError::InvalidJoint);
                        }
                        (1, lo, hi)
                    }
                    None => (0, 0.0, 0.0),
                };
                // SAFETY: world and both bodies are validated above.
                unsafe {
                    ffi::e2d_joint_create_prismatic(
                        self.id,
                        raw_a,
                        raw_b,
                        desc.local_anchor_a.x,
                        desc.local_anchor_a.y,
                        desc.local_angle_a,
                        desc.local_anchor_b.x,
                        desc.local_anchor_b.y,
                        desc.local_angle_b,
                        collide,
                        enable_limit,
                        lo,
                        hi,
                        spring.hertz,
                        spring.damping_ratio,
                    )
                }
            }
        };
        if raw == 0 {
            return Err(Physics2dError::InvalidJoint);
        }
        Ok(Joint2dId {
            raw,
            world: self.owner,
        })
    }

    /// Whether `joint` is still live in this world.
    pub fn is_joint_valid(&self, joint: Joint2dId) -> bool {
        if joint.world != self.owner || joint.raw == 0 {
            return false;
        }
        // SAFETY: joint belongs to this world; Box2D validates its generation.
        unsafe { ffi::e2d_joint_valid(joint.raw) != 0 }
    }

    /// Destroys a 2D joint.
    ///
    /// # Errors
    ///
    /// Returns [`Physics2dError::InvalidJoint`] if the joint was already destroyed or
    /// belongs to another world.
    pub fn destroy_joint(&mut self, joint: Joint2dId) -> Result<(), Physics2dError> {
        if !self.is_joint_valid(joint) {
            return Err(Physics2dError::InvalidJoint);
        }
        // SAFETY: joint was validated above.
        unsafe { ffi::e2d_joint_destroy(joint.raw) };
        Ok(())
    }

    /// Attaches a shape to a body, on layer 0.
    pub fn add_shape(
        &mut self,
        body: BodyId,
        shape: Shape,
        material: Material,
    ) -> Result<(), Physics2dError> {
        self.add_shape_on_layer(body, shape, material, 0)
    }

    /// Attaches a shape to a body on a query layer (`0..64`): queries and movers see it
    /// when their filter includes the layer. It collides with every layer.
    pub fn add_shape_on_layer(
        &mut self,
        body: BodyId,
        shape: Shape,
        material: Material,
        layer: u8,
    ) -> Result<(), Physics2dError> {
        self.add_shape_at(body, shape, Vec2::ZERO, material, layer)
    }

    /// Attaches a shape centred at `center` in body space on the query layer.
    ///
    /// # Errors
    ///
    /// The body, layer, shape or centre is invalid.
    pub fn add_shape_at(
        &mut self,
        body: BodyId,
        shape: Shape,
        center: Vec2,
        material: Material,
        layer: u8,
    ) -> Result<(), Physics2dError> {
        self.add_primitive(body, shape, center, material, layer, false)
            .map(|_| ())
    }

    /// Adds a massless sensor on the layer. The sensor reports overlaps.
    ///
    /// # Errors
    ///
    /// The body, layer or shape is invalid.
    pub fn add_sensor(
        &mut self,
        body: BodyId,
        shape: Shape,
        layer: u8,
    ) -> Result<ShapeId, Physics2dError> {
        self.add_sensor_at(body, shape, Vec2::ZERO, layer)
    }

    /// Adds a massless sensor centred at `center` in body space on the query layer.
    ///
    /// # Errors
    ///
    /// The body, layer, shape or centre is invalid.
    pub fn add_sensor_at(
        &mut self,
        body: BodyId,
        shape: Shape,
        center: Vec2,
        layer: u8,
    ) -> Result<ShapeId, Physics2dError> {
        let material = Material {
            density: 0.0,
            ..Material::default()
        };
        self.add_primitive(body, shape, center, material, layer, true)
    }

    fn add_primitive(
        &mut self,
        body: BodyId,
        shape: Shape,
        center: Vec2,
        material: Material,
        layer: u8,
        sensor: bool,
    ) -> Result<ShapeId, Physics2dError> {
        let raw = self.check(body)?;
        if layer >= 64 {
            return Err(Physics2dError::InvalidLayer);
        }
        let Material {
            density,
            friction,
            restitution,
        } = material;
        let (kind, a, b) = shape.raw().ok_or(Physics2dError::InvalidShape)?;
        if !center.is_finite() {
            return Err(Physics2dError::InvalidShape);
        }
        let [x, y] = center.to_array();
        let layer = i32::from(layer);
        let sensor = i32::from(sensor);
        // SAFETY: the body, local centre and dimensions were checked above.
        let shape = unsafe {
            match kind {
                0 => ffi::e2d_body_add_circle(
                    raw,
                    x,
                    y,
                    a,
                    density,
                    friction,
                    restitution,
                    layer,
                    sensor,
                ),
                1 => ffi::e2d_body_add_box(
                    raw,
                    x,
                    y,
                    a,
                    b,
                    density,
                    friction,
                    restitution,
                    layer,
                    sensor,
                ),
                _ => ffi::e2d_body_add_capsule(
                    raw,
                    x,
                    y,
                    a,
                    b,
                    density,
                    friction,
                    restitution,
                    layer,
                    sensor,
                ),
            }
        };
        self.created_shape(shape)
    }

    /// Attaches a convex polygon in body space on query layer zero.
    ///
    /// # Errors
    ///
    /// The body is invalid, or the points do not form a polygon. See
    /// [`Self::add_polygon_on_layer`].
    pub fn add_polygon(
        &mut self,
        body: BodyId,
        points: &[Vec2],
        material: Material,
    ) -> Result<(), Physics2dError> {
        self.add_polygon_on_layer(body, points, material, 0)
    }

    /// Attaches the convex hull of three to [`MAX_POLYGON_POINTS`] body-space points.
    /// The points can be unordered. The polygon uses the given query layer.
    ///
    /// # Errors
    ///
    /// The body or layer is invalid, or the points are nonfinite or fail to form a hull.
    pub fn add_polygon_on_layer(
        &mut self,
        body: BodyId,
        points: &[Vec2],
        material: Material,
        layer: u8,
    ) -> Result<(), Physics2dError> {
        self.add_polygon_shape(body, points, material, layer, false)
            .map(|_| ())
    }

    /// Adds a massless polygon sensor using a convex hull of the local points.
    ///
    /// # Errors
    ///
    /// The body or layer is invalid, or the points fail to form a hull.
    pub fn add_polygon_sensor(
        &mut self,
        body: BodyId,
        points: &[Vec2],
        layer: u8,
    ) -> Result<ShapeId, Physics2dError> {
        let material = Material {
            density: 0.0,
            ..Material::default()
        };
        self.add_polygon_shape(body, points, material, layer, true)
    }

    fn add_polygon_shape(
        &mut self,
        body: BodyId,
        points: &[Vec2],
        material: Material,
        layer: u8,
        sensor: bool,
    ) -> Result<ShapeId, Physics2dError> {
        let raw = self.check(body)?;
        if layer >= 64 {
            return Err(Physics2dError::InvalidLayer);
        }
        if !(3..=MAX_POLYGON_POINTS).contains(&points.len())
            || points.iter().any(|point| !point.is_finite())
        {
            return Err(Physics2dError::InvalidShape);
        }
        let mut xy = [0.0; 2 * MAX_POLYGON_POINTS];
        for (pair, point) in xy.chunks_exact_mut(2).zip(points) {
            pair.copy_from_slice(&point.to_array());
        }
        // SAFETY: the body belongs to this world and the array has two floats per point.
        let made = unsafe {
            ffi::e2d_body_add_polygon(
                raw,
                xy.as_ptr(),
                points.len() as i32,
                material.density,
                material.friction,
                material.restitution,
                i32::from(layer),
                i32::from(sensor),
            )
        };
        self.created_shape(made)
    }

    fn created_shape(&self, raw: u64) -> Result<ShapeId, Physics2dError> {
        if raw == 0 {
            return Err(Physics2dError::InvalidShape);
        }
        Ok(ShapeId {
            raw,
            world: self.owner,
        })
    }

    /// Moves a kinematic body so it reaches `target` at the end of the next step of `dt`
    /// seconds (its velocity is set for that, so it carries and pushes what it touches).
    pub fn move_kinematic(
        &mut self,
        body: BodyId,
        target: Transform2d,
        dt: f32,
    ) -> Result<(), Physics2dError> {
        let raw = self.check(body)?;
        if dt > 0.0 {
            // SAFETY: the body is valid.
            unsafe {
                ffi::e2d_body_set_target(
                    raw,
                    target.position.x,
                    target.position.y,
                    target.angle,
                    dt,
                )
            };
        }
        Ok(())
    }

    /// Runs a cast through the shim with the reused buffers, growing them when a query
    /// finds more hits than they hold; returns the hits in the buffers' order.
    fn cast(
        &self,
        closest: bool,
        out: &mut Vec<Hit2d>,
        mut query: impl FnMut(*mut f32, *mut u64, i32, i32) -> i32,
    ) {
        let mut buffers = self.query_hits.borrow_mut();
        let (hits, bodies) = &mut *buffers;
        loop {
            let capacity = bodies.len();
            let count = query(
                hits.as_mut_ptr(),
                bodies.as_mut_ptr(),
                capacity as i32,
                i32::from(closest),
            )
            .max(0) as usize;
            if count <= capacity {
                out.extend((0..count).map(|i| {
                    let h = &hits[i * 5..i * 5 + 5];
                    Hit2d {
                        body: self.body_id(bodies[i]),
                        fraction: h[0],
                        point: Vec2::new(h[1], h[2]),
                        normal: Vec2::new(h[3], h[4]),
                    }
                }));
                return;
            }
            let grown = count.next_power_of_two().max(16);
            hits.resize(grown * 5, 0.0);
            bodies.resize(grown, 0);
        }
    }

    /// Sorts hits by fraction then body, keeping the first hit per body.
    fn sort_hits(hits: &mut Vec<Hit2d>, start: usize) {
        let tail = &mut hits[start..];
        tail.sort_unstable_by(|a, b| {
            a.body
                .raw
                .cmp(&b.body.raw)
                .then(a.fraction.total_cmp(&b.fraction))
        });
        let mut end = start;
        for i in start..hits.len() {
            if end == start || hits[end - 1].body != hits[i].body {
                hits[end] = hits[i];
                end += 1;
            }
        }
        hits.truncate(end);
        hits[start..].sort_unstable_by(|a, b| {
            a.fraction
                .total_cmp(&b.fraction)
                .then(a.body.raw.cmp(&b.body.raw))
        });
    }

    /// The closest hit of a ray from `origin` along `translation` (its length is the
    /// range).
    pub fn raycast(&self, origin: Vec2, translation: Vec2, filter: QueryFilter2d) -> Option<Hit2d> {
        let mut out = self.closest.borrow_mut();
        out.clear();
        self.ray(origin, translation, filter, true, &mut out);
        out.first().copied()
    }

    /// Every hit of a ray (one per body), appended to `out` sorted by fraction, then body.
    pub fn raycast_all(
        &self,
        origin: Vec2,
        translation: Vec2,
        filter: QueryFilter2d,
        out: &mut Vec<Hit2d>,
    ) {
        let start = out.len();
        self.ray(origin, translation, filter, false, out);
        Self::sort_hits(out, start);
    }

    fn ray(
        &self,
        origin: Vec2,
        translation: Vec2,
        filter: QueryFilter2d,
        closest: bool,
        out: &mut Vec<Hit2d>,
    ) {
        let ignore = self.ignored_body(filter);
        self.cast(closest, out, |hits, bodies, capacity, closest| {
            // SAFETY: the world is alive; the buffers hold `capacity` hits.
            unsafe {
                ffi::e2d_cast_ray(
                    self.id,
                    origin.x,
                    origin.y,
                    translation.x,
                    translation.y,
                    filter.layers,
                    ignore,
                    closest,
                    hits,
                    bodies,
                    capacity,
                )
            }
        });
    }

    /// The first hit of `shape` placed at `position`, rotated by `angle`, swept along
    /// `translation`. `None` also for invalid shape dimensions.
    pub fn cast_shape(
        &self,
        shape: Shape,
        position: Vec2,
        angle: f32,
        translation: Vec2,
        filter: QueryFilter2d,
    ) -> Option<Hit2d> {
        let mut out = self.closest.borrow_mut();
        out.clear();
        self.sweep(shape, position, angle, translation, filter, true, &mut out);
        out.first().copied()
    }

    /// Every hit of a swept shape (one per body), appended to `out` sorted by fraction,
    /// then body.
    pub fn cast_shape_all(
        &self,
        shape: Shape,
        position: Vec2,
        angle: f32,
        translation: Vec2,
        filter: QueryFilter2d,
        out: &mut Vec<Hit2d>,
    ) {
        let start = out.len();
        self.sweep(shape, position, angle, translation, filter, false, out);
        Self::sort_hits(out, start);
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep(
        &self,
        shape: Shape,
        position: Vec2,
        angle: f32,
        translation: Vec2,
        filter: QueryFilter2d,
        closest: bool,
        out: &mut Vec<Hit2d>,
    ) {
        let Some((kind, a, b)) = shape.raw() else {
            return;
        };
        let ignore = self.ignored_body(filter);
        self.cast(closest, out, |hits, bodies, capacity, closest| {
            // SAFETY: the world is alive; the buffers hold `capacity` hits.
            unsafe {
                ffi::e2d_cast_shape(
                    self.id,
                    kind,
                    a,
                    b,
                    position.x,
                    position.y,
                    angle,
                    translation.x,
                    translation.y,
                    filter.layers,
                    ignore,
                    closest,
                    hits,
                    bodies,
                    capacity,
                )
            }
        });
    }

    /// Bodies whose shapes overlap `shape` at `position`, rotated by `angle`, appended to
    /// `out` (once each, sorted by id).
    pub fn overlap_shape(
        &self,
        shape: Shape,
        position: Vec2,
        angle: f32,
        filter: QueryFilter2d,
        out: &mut Vec<BodyId>,
    ) {
        let Some((kind, a, b)) = shape.raw() else {
            return;
        };
        let ignore = self.ignored_body(filter);
        let start = out.len();
        let mut buffers = self.query_hits.borrow_mut();
        let bodies = &mut buffers.1;
        loop {
            let capacity = bodies.len();
            // SAFETY: the world is alive; `bodies` holds `capacity` ids.
            let count = unsafe {
                ffi::e2d_overlap_shape(
                    self.id,
                    kind,
                    a,
                    b,
                    position.x,
                    position.y,
                    angle,
                    filter.layers,
                    ignore,
                    bodies.as_mut_ptr(),
                    capacity as i32,
                )
            }
            .max(0) as usize;
            if count <= capacity {
                out.extend(bodies[..count].iter().map(|&body| self.body_id(body)));
                break;
            }
            bodies.resize(count.next_power_of_two().max(16), 0);
        }
        out[start..].sort_unstable_by_key(|body| body.raw);
        let mut end = start;
        for i in start..out.len() {
            if end == start || out[end - 1] != out[i] {
                out[end] = out[i];
                end += 1;
            }
        }
        out.truncate(end);
    }

    /// Moves `mover` with `velocity` (m/s, including gravity and jumps) for `dt` seconds:
    /// collide and slide, slope limit, ground detection and snapping. To ride moving
    /// platforms, add `mover.ground`'s velocity to the velocity you pass. Call it before
    /// [`World2d::step`].
    pub fn move_mover(&self, mover: &mut Mover2d, velocity: Vec2, dt: f32) {
        engine_profiler::zone!("physics2d::move_mover");
        let height = mover.height.max(2.0 * mover.radius);
        let input = [
            mover.position.x,
            mover.position.y,
            velocity.x,
            velocity.y,
            dt.max(0.0),
            mover.radius,
            height,
            mover.max_slope.cos(),
            mover.snap_to_ground.max(0.0),
            if mover.ground.is_some() { 1.0 } else { 0.0 },
        ];
        let mut out = [0.0f32; 11];
        let mut ground_body = 0u64;
        // SAFETY: the world is alive; `input` holds 10 floats and `out` 11.
        unsafe {
            ffi::e2d_mover_move(
                self.id,
                input.as_ptr(),
                mover.filter.layers,
                out.as_mut_ptr(),
                &mut ground_body,
            )
        };
        mover.position = Vec2::new(out[0], out[1]);
        mover.velocity = Vec2::new(out[2], out[3]);
        mover.ground = (out[10] != 0.0).then(|| Ground2d {
            body: self.body_id(ground_body),
            normal: Vec2::new(out[4], out[5]),
            point: Vec2::new(out[6], out[7]),
            velocity: Vec2::new(out[8], out[9]),
        });
    }

    /// Advances the world by `dt` seconds with `substeps` solver substeps (Box2D
    /// recommends 4).
    pub fn step(&mut self, dt: f32, substeps: u32) {
        engine_profiler::zone!("physics2d::step");
        // SAFETY: the world is alive.
        unsafe { ffi::e2d_world_step(self.id, dt, substeps.max(1) as i32) };
        // Gather begin-contact events; grow the buffer once if the step had more.
        loop {
            let capacity = self.raw.len() / 2;
            // SAFETY: `raw` has room for `capacity` pairs.
            let count = unsafe {
                ffi::e2d_world_begin_contacts(self.id, self.raw.as_mut_ptr(), capacity as i32)
            } as usize;
            if count <= capacity {
                self.contacts.clear();
                self.contacts
                    .extend(self.raw[..count * 2].chunks_exact(2).map(|p| ContactBegin {
                        a: BodyId {
                            raw: p[0],
                            world: self.owner,
                        },
                        b: BodyId {
                            raw: p[1],
                            world: self.owner,
                        },
                    }));
                break;
            }
            self.raw.resize(count.next_power_of_two() * 2, 0);
        }
        self.collect_sensors();
    }

    fn collect_sensors(&mut self) {
        self.sensors.clear();
        loop {
            let capacity = self.sensor_raw.len() / SENSOR_WORDS;
            // SAFETY: the world is alive and the buffer has SENSOR_WORDS u64s for each
            // of the capacity events.
            let count = unsafe {
                ffi::e2d_world_sensor_events(self.id, self.sensor_raw.as_mut_ptr(), capacity as i32)
            } as usize;
            if count > capacity {
                self.sensor_raw
                    .resize(count.next_power_of_two() * SENSOR_WORDS, 0);
                continue;
            }
            let owner = self.owner;
            let shape = |raw| ShapeId { raw, world: owner };
            let body = |raw| (raw != 0).then_some(BodyId { raw, world: owner });
            self.sensors.extend(
                self.sensor_raw[..count * SENSOR_WORDS]
                    .chunks_exact(SENSOR_WORDS)
                    .map(|event| SensorEvent {
                        sensor: shape(event[0]),
                        visitor: shape(event[1]),
                        sensor_body: body(event[2]),
                        visitor_body: body(event[3]),
                        began: event[4] != 0,
                    }),
            );
            return;
        }
    }

    /// Sensor entries and exits from the last step. Exits can refer to removed shapes.
    pub fn sensor_events(&self) -> &[SensorEvent] {
        &self.sensors
    }

    /// Bodies that started touching during the last step, in Box2D's order (which is
    /// deterministic).
    pub fn contact_begins(&self) -> &[ContactBegin] {
        &self.contacts
    }

    /// Number of awake bodies.
    pub fn awake_bodies(&self) -> u32 {
        // SAFETY: the world is alive.
        unsafe { ffi::e2d_world_awake_bodies(self.id) }.max(0) as u32
    }

    /// Summary counts of the world and its last step.
    pub fn stats(&self) -> Physics2dStats {
        Physics2dStats {
            bodies: self.body_count,
            awake_bodies: self.awake_bodies(),
            contact_begins: self.contacts.len() as u32,
            sensor_events: self.sensors.len() as u32,
        }
    }

    /// Position and rotation of a body.
    pub fn transform(&self, body: BodyId) -> Result<Transform2d, Physics2dError> {
        let raw = self.check(body)?;
        let mut out = [0.0f32; 3];
        // SAFETY: the body is valid; `out` holds three floats.
        unsafe { ffi::e2d_body_transform(raw, out.as_mut_ptr()) };
        Ok(Transform2d {
            position: Vec2::new(out[0], out[1]),
            angle: out[2],
        })
    }

    /// Teleports a body.
    pub fn set_transform(
        &mut self,
        body: BodyId,
        transform: Transform2d,
    ) -> Result<(), Physics2dError> {
        let raw = self.check(body)?;
        let Transform2d { position, angle } = transform;
        // SAFETY: the body is valid.
        unsafe { ffi::e2d_body_set_transform(raw, position.x, position.y, angle) };
        Ok(())
    }

    /// Linear and angular velocity of a body.
    pub fn velocity(&self, body: BodyId) -> Result<Velocity2d, Physics2dError> {
        let raw = self.check(body)?;
        let mut out = [0.0f32; 3];
        // SAFETY: the body is valid; `out` holds three floats.
        unsafe { ffi::e2d_body_velocity(raw, out.as_mut_ptr()) };
        Ok(Velocity2d {
            linear: Vec2::new(out[0], out[1]),
            angular: out[2],
        })
    }

    /// Sets a body's velocity (wakes it).
    pub fn set_velocity(
        &mut self,
        body: BodyId,
        velocity: Velocity2d,
    ) -> Result<(), Physics2dError> {
        let raw = self.check(body)?;
        let Velocity2d { linear, angular } = velocity;
        // SAFETY: the body is valid.
        unsafe { ffi::e2d_body_set_velocity(raw, linear.x, linear.y, angular) };
        Ok(())
    }
}

impl Drop for World2d {
    fn drop(&mut self) {
        let _guard = WORLDS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: the world is alive and destroyed once.
        unsafe { ffi::e2d_world_destroy(self.id) };
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    #[test]
    fn stats_tracks_bodies_awake_contacts_and_sensors() {
        let mut world = World2d::new(Vec2::new(0.0, -10.0));
        assert_eq!(world.stats(), Physics2dStats::default());

        let floor = world.create_body(BodyKind::Static, Vec2::ZERO, 0.0);
        world
            .add_shape(
                floor,
                Shape::Box {
                    half_extents: Vec2::new(10.0, 0.5),
                },
                Material::default(),
            )
            .unwrap();

        let sensor = world.create_body(BodyKind::Static, Vec2::new(0.0, 1.0), 0.0);
        world
            .add_sensor(
                sensor,
                Shape::Box {
                    half_extents: Vec2::new(2.0, 0.5),
                },
                0,
            )
            .unwrap();

        let box_body = world.create_body(BodyKind::Dynamic, Vec2::new(0.0, 1.1), 0.0);
        world
            .add_shape(
                box_body,
                Shape::Box {
                    half_extents: Vec2::splat(0.5),
                },
                Material::default(),
            )
            .unwrap();

        assert_eq!(world.stats().bodies, 3);
        let mut saw_contact = false;
        let mut saw_sensor = false;
        for _ in 0..30 {
            world.step(1.0 / 60.0, 4);
            let s = world.stats();
            assert_eq!(s.bodies, 3);
            saw_contact |= s.contact_begins > 0;
            saw_sensor |= s.sensor_events > 0;
        }
        assert!(saw_contact, "expected dynamic body to touch floor");
        assert!(saw_sensor, "expected dynamic body to overlap sensor");

        world.destroy_body(box_body).unwrap();
        assert_eq!(world.stats().bodies, 2);
        // Invalid second destroy does not underflow or decrement again.
        assert!(world.destroy_body(box_body).is_err());
        assert_eq!(world.stats().bodies, 2);
    }
}
