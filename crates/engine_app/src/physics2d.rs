//! Scene bodies and colliders in the XY plane (ADR 0125, E13-5).

use crate::joints::JointDiagnostic;
use crate::joints2d::{Joint2d, JointSync2d, SavedJoint2d};
use engine_core::math::{Affine3A, Mat2, Quat, Vec2, Vec3};
use engine_ecs::{Entity, QueryState, Transform, Without, World};
use engine_physics2d::{
    BodyId, BodyKind, MAX_POLYGON_POINTS, Material, Physics2dError, Shape, ShapeId, Transform2d,
    Velocity2d, World2d,
};
use engine_reflect::Reflect;
use engine_runtime::{Disabled, Inactive};
use engine_save::{LoadedSave, SaveImage, SceneId};
use std::collections::{BTreeMap, HashMap};

/// What drives a 2D body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum Motion2d {
    /// Geometry that stands still.
    Static,
    /// Follows the scene transform and pushes dynamic bodies.
    Kinematic,
    /// Moves under gravity and contacts.
    #[default]
    Dynamic,
}

impl From<Motion2d> for BodyKind {
    fn from(motion: Motion2d) -> Self {
        match motion {
            Motion2d::Static => Self::Static,
            Motion2d::Kinematic => Self::Kinematic,
            Motion2d::Dynamic => Self::Dynamic,
        }
    }
}

/// Motion for an entity with a [`Collider2d`]. A collider by itself is static.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
pub struct Body2d {
    /// What drives the body.
    pub motion: Motion2d,
}

engine_ecs::reflect_component!(Body2d);

/// Which local dimensions a collider uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum ColliderShape2d {
    /// A box in local XY.
    #[default]
    Box,
    /// A circle.
    Circle,
    /// A capsule along local Y.
    Capsule,
    /// Convex hull of three to eight points in local XY.
    Polygon,
}

/// A shape on an entity's XY transform and the surface it gives Box2D.
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct Collider2d {
    /// Local geometry.
    pub shape: ColliderShape2d,
    /// Translation of the shape in the entity's local XY plane.
    pub offset: Vec2,
    /// Half the dimensions of a box.
    pub half_extents: Vec2,
    /// The radius of a circle or capsule.
    pub radius: f32,
    /// Half the distance between the centres of a capsule's caps.
    pub half_length: f32,
    /// Local points of a polygon's hull.
    pub points: Vec<Vec2>,
    /// Mass per square metre.
    pub density: f32,
    /// Coulomb friction.
    pub friction: f32,
    /// Bounciness.
    pub restitution: f32,
    /// A layer for casts and overlaps, from 0 to 63.
    pub layer: u8,
    /// Reports overlaps without pushing other bodies or adding mass.
    pub sensor: bool,
}

impl Default for Collider2d {
    fn default() -> Self {
        let material = Material::default();
        Self {
            shape: ColliderShape2d::Box,
            offset: Vec2::ZERO,
            half_extents: Vec2::splat(0.5),
            radius: 0.5,
            half_length: 0.5,
            points: Vec::new(),
            density: material.density,
            friction: material.friction,
            restitution: material.restitution,
            layer: 0,
            sensor: false,
        }
    }
}

engine_ecs::reflect_component!(Collider2d);

/// The boundary used by a scene collider, in world metres. The vertices are
/// the centres of one or two round caps, or the corners of a convex polygon.
#[derive(Clone, Copy, Debug)]
pub struct ColliderOutline2d {
    vertices: [Vec2; MAX_POLYGON_POINTS],
    len: usize,
    /// The radius of a circle or capsule. Zero for polygons and boxes.
    pub radius: f32,
}

impl ColliderOutline2d {
    /// One centre for a circle, two for a capsule, or a polygon in boundary order.
    pub fn vertices(&self) -> &[Vec2] {
        &self.vertices[..self.len]
    }
}

impl Collider2d {
    /// The maximum number of local points of a polygon.
    pub const MAX_POINTS: usize = MAX_POLYGON_POINTS;

    /// Preview this collider at an entity's current transform, without creating
    /// a body or stepping the simulation. Returns `None` for disabled entities,
    /// invalid shapes and singular XY transforms. See [`ColliderOutline2d`].
    ///
    /// ```
    /// use engine_app::Collider2d;
    /// use engine_ecs::{Transform, World};
    /// let mut world = World::new();
    /// let e = world.spawn((Transform::IDENTITY,));
    /// let outline = Collider2d::default().world_outline(&world, e).unwrap();
    /// assert_eq!(outline.vertices().len(), 4);
    /// ```
    pub fn world_outline(&self, world: &World, e: Entity) -> Option<ColliderOutline2d> {
        let input = Input::read(world, e, self, None, *world.get::<Transform>(e)?)?;
        let rotation = Mat2::from_angle(input.pose.angle);
        let place = |p: Vec2| input.pose.position + rotation * p;
        let offset = input.description.offset;
        let mut vertices = [Vec2::ZERO; MAX_POLYGON_POINTS];
        let (len, radius) = match input.description.shape {
            Geometry::Primitive(Shape::Box { half_extents }) => {
                let [x, y] = half_extents.to_array();
                for (vertex, p) in vertices.iter_mut().zip([
                    Vec2::new(-x, -y),
                    Vec2::new(x, -y),
                    Vec2::new(x, y),
                    Vec2::new(-x, y),
                ]) {
                    *vertex = place(offset + p);
                }
                (4, 0.0)
            }
            Geometry::Primitive(Shape::Circle { radius }) => {
                vertices[0] = place(offset);
                (1, radius)
            }
            Geometry::Primitive(Shape::Capsule {
                half_length,
                radius,
            }) => {
                vertices[0] = place(offset - Vec2::Y * half_length);
                vertices[1] = place(offset + Vec2::Y * half_length);
                (2, radius)
            }
            Geometry::Polygon { mut points, count } => {
                // Box2D welds in body space after applying the local offset.
                let points = &mut points[..count];
                for point in &mut *points {
                    *point += offset;
                }
                let boundary = engine_physics2d::polygon_hull(points);
                if boundary.len() < 3 {
                    return None;
                }
                for (vertex, &point) in vertices.iter_mut().zip(boundary) {
                    *vertex = place(point);
                }
                (boundary.len(), 0.0)
            }
        };
        if !radius.is_finite() || vertices[..len].iter().any(|v| !v.is_finite()) {
            return None;
        }
        Some(ColliderOutline2d {
            vertices,
            len,
            radius,
        })
    }
}

/// An overlap between a scene sensor and another scene collider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorEvent2d {
    /// The sensor's entity. It can have despawned by the time an exit arrives.
    pub sensor: Entity,
    /// The visitor's entity. It can have despawned by the time an exit arrives.
    pub visitor: Entity,
    /// True for entry and false for exit.
    pub began: bool,
}

/// Scene sensor events from the last fixed step, stored as a world resource.
#[derive(Default)]
pub struct SensorEvents2d {
    events: Vec<SensorEvent2d>,
    stamp: Option<(ShapeId, u64)>,
}

impl SensorEvents2d {
    /// The step's exits followed by its entries, in each native array's order.
    pub fn events(&self) -> &[SensorEvent2d] {
        &self.events
    }

    pub(crate) fn stamp(&self) -> Option<(ShapeId, u64)> {
        self.stamp
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Geometry {
    Primitive(Shape),
    Polygon {
        points: [Vec2; MAX_POLYGON_POINTS],
        count: usize,
    },
}

fn polygon(points: &[Vec2], x: Vec2, y: Vec2) -> Option<Geometry> {
    if !(3..=MAX_POLYGON_POINTS).contains(&points.len())
        || points.iter().any(|point| !point.is_finite())
    {
        return None;
    }
    let mut placed = [Vec2::ZERO; MAX_POLYGON_POINTS];
    for (out, point) in placed.iter_mut().zip(points) {
        *out = x * point.x + y * point.y;
    }
    Some(Geometry::Polygon {
        points: placed,
        count: points.len(),
    })
}

#[derive(Clone, Copy, PartialEq)]
struct Description {
    motion: Motion2d,
    shape: Geometry,
    offset: Vec2,
    material: Material,
    layer: u8,
    sensor: bool,
}

impl Description {
    fn new(collider: &Collider2d, motion: Motion2d, x: Vec2, y: Vec2) -> Option<Self> {
        let offset = x * collider.offset.x + y * collider.offset.y;
        if !offset.is_finite()
            || collider.layer >= 64
            || [collider.density, collider.friction, collider.restitution]
                .into_iter()
                .any(|value| !value.is_finite() || value < 0.0)
            || collider.restitution > 1.0
        {
            return None;
        }
        let scale = Vec2::new(x.length(), y.length());
        let half = collider.half_extents;
        let valid_box = half.is_finite() && half.min_element() > 0.0;
        let radius = collider.radius;
        let half_length = collider.half_length;
        let valid_radius = radius.is_finite() && radius > 0.0;
        let shape = match collider.shape {
            ColliderShape2d::Box if valid_box && y.x.abs() > 1e-5 => {
                let [a, b] = half.to_array();
                polygon(
                    &[
                        Vec2::new(-a, -b),
                        Vec2::new(a, -b),
                        Vec2::new(a, b),
                        Vec2::new(-a, b),
                    ],
                    x,
                    y,
                )?
            }
            ColliderShape2d::Box if valid_box => Geometry::Primitive(Shape::Box {
                half_extents: half * scale,
            }),
            ColliderShape2d::Circle if valid_radius => Geometry::Primitive(Shape::Circle {
                radius: radius * scale.max_element(),
            }),
            ColliderShape2d::Capsule
                if valid_radius && half_length.is_finite() && half_length >= 0.0 =>
            {
                Geometry::Primitive(Shape::Capsule {
                    half_length: half_length * scale.y,
                    radius: radius * scale.max_element(),
                })
            }
            ColliderShape2d::Polygon => polygon(&collider.points, x, y)?,
            _ => return None,
        };
        Some(Self {
            motion,
            shape,
            offset,
            material: Material {
                density: collider.density,
                friction: collider.friction,
                restitution: collider.restitution,
            },
            layer: collider.layer,
            sensor: collider.sensor,
        })
    }

    fn attach(self, world: &mut World2d, body: BodyId) -> Result<(), Physics2dError> {
        match self.shape {
            Geometry::Primitive(shape) if self.sensor => world
                .add_sensor_at(body, shape, self.offset, self.layer)
                .map(|_| ()),
            Geometry::Primitive(shape) => {
                world.add_shape_at(body, shape, self.offset, self.material, self.layer)
            }
            Geometry::Polygon { mut points, count } => {
                let points = &mut points[..count];
                for point in &mut *points {
                    *point += self.offset;
                }
                if self.sensor {
                    world
                        .add_polygon_sensor(body, points, self.layer)
                        .map(|_| ())
                } else {
                    world.add_polygon_on_layer(body, points, self.material, self.layer)
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Input {
    entity: Entity,
    description: Description,
    basis: Mat2,
    local: Transform,
    parent: Affine3A,
    pose: Transform2d,
}

fn xy_basis(transform: Affine3A) -> Mat2 {
    Mat2::from_cols(
        Vec3::from(transform.matrix3.x_axis).truncate(),
        Vec3::from(transform.matrix3.y_axis).truncate(),
    )
}

impl Input {
    fn read(
        world: &World,
        entity: Entity,
        collider: &Collider2d,
        body: Option<&Body2d>,
        local: Transform,
    ) -> Option<Self> {
        if world.get::<Disabled>(entity).is_some() {
            return None;
        }
        let mut parent = Affine3A::IDENTITY;
        let mut at = world.parent(entity);
        while let Some(ancestor) = at {
            if world.get::<Disabled>(ancestor).is_some() {
                return None;
            }
            if let Some(transform) = world.get::<Transform>(ancestor) {
                parent = transform.to_affine() * parent;
            }
            at = world.parent(ancestor);
        }
        let placed = parent * local.to_affine();
        let basis = xy_basis(placed);
        let (x, y) = (basis.x_axis, basis.y_axis);
        let at = Vec3::from(placed.translation);
        if !at.is_finite()
            || !x.is_finite()
            || !y.is_finite()
            || x.perp_dot(y).abs() <= 1e-8
            || xy_basis(parent).determinant().abs() <= 1e-8
        {
            return None;
        }
        let angle = x.y.atan2(x.x);
        let (sin, cos) = angle.sin_cos();
        let unrotate =
            |axis: Vec2| Vec2::new(axis.x * cos + axis.y * sin, axis.y * cos - axis.x * sin);
        let parent_basis = xy_basis(parent);
        let scale_x2 = parent_basis.x_axis.length_squared();
        let tolerance = 8.0 * f32::EPSILON * scale_x2;
        let uniform = (parent_basis.y_axis.length_squared() - scale_x2).abs() <= tolerance
            && parent_basis.x_axis.dot(parent_basis.y_axis).abs() <= tolerance;
        let (body_x, body_y) = if uniform && local.rotation.x == 0.0 && local.rotation.y == 0.0 {
            // Turning a body under a uniform placement keeps its collider.
            let scale = scale_x2.sqrt();
            let sign = (parent_basis.determinant() * local.scale.x).signum();
            (
                Vec2::new(scale * local.scale.x.abs(), 0.0),
                Vec2::new(0.0, scale * local.scale.y * sign),
            )
        } else {
            (unrotate(x), unrotate(y))
        };
        let description = Description::new(
            collider,
            body.map_or(Motion2d::Static, |body| body.motion),
            body_x,
            body_y,
        )?;
        Some(Self {
            entity,
            description,
            basis: Mat2::from_cols(body_x, body_y),
            local,
            parent,
            pose: Transform2d {
                position: at.truncate(),
                angle,
            },
        })
    }

    fn placed(self, pose: Transform2d) -> Transform {
        let inverse = xy_basis(self.parent).inverse();
        let (sin, cos) = pose.angle.sin_cos();
        let direction = inverse * Vec2::new(cos, sin) * self.local.scale.x.signum();
        let angle = direction.y.atan2(direction.x);
        let origin = self
            .parent
            .transform_point3(Vec3::new(0.0, 0.0, self.local.translation.z))
            .truncate();
        let at = inverse * (pose.position - origin);
        let mut local = self.local;
        local.translation = at.extend(local.translation.z);
        local.rotation = Quat::from_rotation_z(angle);
        local
    }
}

struct Placed {
    description: Description,
    body: Option<BodyId>,
    basis: Mat2,
    local: Transform,
    parent: Affine3A,
    tick: u64,
}

#[derive(Default, Reflect)]
struct SavedBody2d {
    id_high: u64,
    id_low: u64,
    position: [f32; 2],
    angle: f32,
    linear: [f32; 2],
    angular: f32,
}

#[derive(Default, Reflect)]
struct Physics2dState {
    bodies: Vec<SavedBody2d>,
    joints: Vec<SavedJoint2d>,
}

type Colliders = QueryState<
    (
        Entity,
        &'static Collider2d,
        Option<&'static Body2d>,
        &'static Transform,
    ),
    Without<Inactive>,
>;

/// A Box2D world synchronized with the scene's active 2D colliders and [`Joint2d`] components.
pub struct ScenePhysics2d {
    backend: World2d,
    colliders: Colliders,
    inputs: Vec<Input>,
    bodies: BTreeMap<Entity, Placed>,
    entities: HashMap<BodyId, Entity>,
    sensor_pairs: HashMap<[ShapeId; 2], (Entity, Entity)>,
    joints: JointSync2d,
    body_epoch: u64,
    tick: u64,
}

impl ScenePhysics2d {
    /// A world that simulates on the XY plane.
    pub fn new(world: &mut World, gravity: Vec2) -> Self {
        world.remove_resource::<SensorEvents2d>();
        Self {
            backend: World2d::new(gravity),
            colliders: QueryState::new(world),
            inputs: Vec::new(),
            bodies: BTreeMap::new(),
            entities: HashMap::new(),
            sensor_pairs: HashMap::new(),
            joints: JointSync2d::new(),
            body_epoch: 0,
            tick: 0,
        }
    }

    /// The Box2D world, for casts, overlaps and contacts.
    pub fn backend(&self) -> &World2d {
        &self.backend
    }

    /// The Box2D world, for game code to control the bodies.
    pub fn backend_mut(&mut self) -> &mut World2d {
        &mut self.backend
    }

    /// Summary counts of the 2D physics world and its last step.
    pub fn stats(&self) -> engine_physics2d::Physics2dStats {
        self.backend.stats()
    }

    /// The current Box2D body of a scene entity.
    pub fn body_of(&self, entity: Entity) -> Option<BodyId> {
        self.bodies.get(&entity)?.body
    }

    /// The scene entity associated with a Box2D body.
    pub fn entity_of(&self, body: BodyId) -> Option<Entity> {
        self.entities.get(&body).copied()
    }

    /// Live diagnostic state of a 2D [`Joint2d`] entity.
    pub fn joint_diagnostic(&self, entity: Entity) -> Option<JointDiagnostic> {
        self.joints.diagnostic(entity)
    }

    /// Number of active Box2D joints currently bound in this world.
    pub fn active_joint_count(&self) -> usize {
        self.joints.active_count()
    }

    /// Synchronizes all active [`Joint2d`] components against the live Box2D bodies.
    pub fn sync_joints(&mut self, world: &mut World) {
        let bodies = &self.bodies;
        self.joints
            .sync(world, &mut self.backend, self.body_epoch, |e| {
                bodies.get(&e).and_then(|p| p.body.map(|id| (id, p.basis)))
            });
    }

    /// Writes dynamic body velocities/poses and bound 2D joint reference frames into `image`.
    pub fn save(&self, world: &World, image: &mut SaveImage) {
        let mut bodies = Vec::new();
        for (&entity, placed) in &self.bodies {
            if placed.description.motion != Motion2d::Dynamic {
                continue;
            }
            if let (Some(&id), Some(body_id)) = (world.get::<SceneId>(entity), placed.body)
                && let (Ok(t), Ok(v)) = (
                    self.backend.transform(body_id),
                    self.backend.velocity(body_id),
                )
            {
                let v_id = id.as_u128();
                bodies.push(SavedBody2d {
                    id_high: (v_id >> 64) as u64,
                    id_low: v_id as u64,
                    position: t.position.to_array(),
                    angle: t.angle,
                    linear: v.linear.to_array(),
                    angular: v.angular,
                });
            }
        }
        bodies.sort_unstable_by_key(|b| (b.id_high, b.id_low));
        let joints = self.joints.save(world);
        if !bodies.is_empty() || !joints.is_empty() {
            image.set_state("physics2d", &Physics2dState { bodies, joints });
        }
    }

    /// Restores dynamic body poses/velocities and bound 2D joint reference frames from `save`.
    pub fn restore(&mut self, world: &mut World, save: &LoadedSave) {
        let Ok(Some(state)) = save.state::<Physics2dState>("physics2d") else {
            return;
        };
        // Detach existing joints and seed saved bound frames before re-syncing colliders & joints.
        self.joints.restore(&mut self.backend, &state.joints);
        self.sync_colliders(world, 1.0 / 60.0);
        if !state.bodies.is_empty() {
            let mut by_id: HashMap<u128, Entity> = HashMap::with_capacity(self.bodies.len());
            for &entity in self.bodies.keys() {
                if let Some(&id) = world.get::<SceneId>(entity) {
                    by_id.insert(id.as_u128(), entity);
                }
            }
            for saved in &state.bodies {
                let key = (u128::from(saved.id_high) << 64) | u128::from(saved.id_low);
                if let Some(&entity) = by_id.get(&key)
                    && let Some(body_id) = self.body_of(entity)
                {
                    let _ = self.backend.set_transform(
                        body_id,
                        Transform2d {
                            position: Vec2::from_array(saved.position),
                            angle: saved.angle,
                        },
                    );
                    let _ = self.backend.set_velocity(
                        body_id,
                        Velocity2d {
                            linear: Vec2::from_array(saved.linear),
                            angular: saved.angular,
                        },
                    );
                }
            }
        }
        self.body_epoch = self.body_epoch.wrapping_add(1);
        self.sync_joints(world);
    }

    /// Synchronizes colliders and 2D joints, takes a fixed Box2D step and places dynamic bodies.
    pub fn step(&mut self, world: &mut World, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        engine_profiler::zone!("app::ScenePhysics2d::step");
        self.sync_colliders(world, dt);
        self.sync_joints(world);
        self.backend.step(dt, 4);
        for &input in &self.inputs {
            if input.description.motion != Motion2d::Dynamic {
                continue;
            }
            if let Some(body) = self.bodies.get_mut(&input.entity)
                && let Some(id) = body.body
                && let Ok(pose) = self.backend.transform(id)
            {
                let local = input.placed(pose);
                if local != input.local
                    && let Some(transform) = world.get_mut::<Transform>(input.entity)
                {
                    *transform = local;
                }
                body.local = local;
            }
        }
        self.publish_sensors(world);
    }

    fn sync_colliders(&mut self, world: &World, dt: f32) {
        self.tick = self.tick.wrapping_add(1);
        self.inputs.clear();
        self.inputs.extend(
            self.colliders
                .iter_readonly(world)
                .filter_map(|(e, c, body, t)| Input::read(world, e, c, body, *t)),
        );
        self.inputs.sort_unstable_by_key(|input| input.entity);
        let tick = self.tick;
        let backend = &mut self.backend;
        let entities = &mut self.entities;
        let joints = &mut self.joints;
        let mut bodies_changed = false;
        for &input in &self.inputs {
            let body = self.bodies.entry(input.entity).or_insert_with(|| {
                bodies_changed = true;
                Self::make(backend, entities, input, tick)
            });
            if input.description != body.description {
                let velocity = body.body.and_then(|id| {
                    let velocity = backend.velocity(id).ok();
                    joints.detach_body(backend, id);
                    let _ = backend.destroy_body(id);
                    entities.remove(&id);
                    velocity
                });
                *body = Self::make(backend, entities, input, tick);
                bodies_changed = true;
                if input.description.motion == Motion2d::Dynamic
                    && let (Some(id), Some(velocity)) = (body.body, velocity)
                {
                    let _ = backend.set_velocity(id, velocity);
                }
            }
            if let Some(id) = body.body {
                match input.description.motion {
                    Motion2d::Kinematic => {
                        if backend.transform(id).is_ok_and(|at| {
                            at.position.distance_squared(input.pose.position) < 1e-8
                                && (at.angle - input.pose.angle).cos() > 1.0 - 4.0 * f32::EPSILON
                        }) {
                            let _ = backend.set_velocity(id, Velocity2d::default());
                        } else {
                            let _ = backend.move_kinematic(id, input.pose, dt);
                        }
                    }
                    _ if input.local != body.local || input.parent != body.parent => {
                        let _ = backend.set_transform(id, input.pose);
                    }
                    _ => {}
                }
            }
            body.basis = input.basis;
            body.tick = tick;
            body.local = input.local;
            body.parent = input.parent;
        }
        self.bodies.retain(|_, body| {
            if body.tick == tick {
                return true;
            }
            if let Some(id) = body.body {
                joints.detach_body(backend, id);
                let _ = backend.destroy_body(id);
                entities.remove(&id);
                bodies_changed = true;
            }
            false
        });
        if bodies_changed {
            self.body_epoch = self.body_epoch.wrapping_add(1);
        }
    }

    fn publish_sensors(&mut self, world: &mut World) {
        let raw = self.backend.sensor_events();
        if !raw.is_empty() && world.resource::<SensorEvents2d>().is_none() {
            world.insert_resource(SensorEvents2d::default());
        }
        let Some(published) = world.resource_mut::<SensorEvents2d>() else {
            return;
        };
        published.events.clear();
        // End a removed shape's overlap before starting one with its replacement.
        let exits = raw.iter().filter(|event| !event.began);
        let entries = raw.iter().filter(|event| event.began);
        for event in exits.chain(entries) {
            let pair = [event.sensor, event.visitor];
            let endpoints = if event.began {
                let (Some(&sensor), Some(&visitor)) = (
                    event.sensor_body.and_then(|id| self.entities.get(&id)),
                    event.visitor_body.and_then(|id| self.entities.get(&id)),
                ) else {
                    continue;
                };
                self.sensor_pairs.insert(pair, (sensor, visitor));
                Some((sensor, visitor))
            } else {
                // A native exit's shapes may be gone. The entry kept their entities.
                self.sensor_pairs.remove(&pair)
            };
            if let Some((sensor, visitor)) = endpoints {
                published.events.push(SensorEvent2d {
                    sensor,
                    visitor,
                    began: event.began,
                });
            }
        }
        // The shape ID also identifies its world across Play runs.
        published.stamp = raw
            .first()
            .filter(|_| !published.events.is_empty())
            .map(|event| (event.sensor, self.tick));
    }

    fn make(
        backend: &mut World2d,
        entities: &mut HashMap<BodyId, Entity>,
        input: Input,
        tick: u64,
    ) -> Placed {
        let pose = input.pose;
        let id = backend.create_body(input.description.motion.into(), pose.position, pose.angle);
        let body = match input.description.attach(backend, id) {
            Ok(()) => {
                entities.insert(id, input.entity);
                Some(id)
            }
            Err(error) => {
                let _ = backend.destroy_body(id);
                log::warn!(target: "engine_app::physics2d", "Collider on {:?} failed ({error})", input.entity);
                None
            }
        };
        Placed {
            description: input.description,
            body,
            basis: input.basis,
            local: input.local,
            parent: input.parent,
            tick,
        }
    }
}

fn from_scene(world: &mut World) -> Option<Box<ScenePhysics2d>> {
    if world.component_id::<Collider2d>().is_none() && world.component_id::<Joint2d>().is_none() {
        return None;
    }
    Some(Box::new(ScenePhysics2d::new(world, Vec2::new(0.0, -9.81))))
}

/// Makes the authored geometry available to the first script tick.
pub(crate) fn prepare(physics: &mut Option<Box<ScenePhysics2d>>, world: &mut World, dt: f32) {
    if physics.is_none()
        && let Some(mut initial) = from_scene(world)
    {
        initial.sync_colliders(world, dt);
        initial.sync_joints(world);
        *physics = Some(initial);
    }
}

pub(crate) fn step(physics: &mut Option<Box<ScenePhysics2d>>, world: &mut World, dt: f32) {
    if physics.is_none() {
        *physics = from_scene(world);
    }
    if let Some(physics) = physics {
        physics.step(world, dt);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use engine_scene::{Name, SceneId, SceneRegistry};

    #[test]
    fn outlines_use_the_body_basis_and_the_native_hull() {
        let mut world = World::new();
        let parent = world
            .spawn((Transform::from_xyz(3.0, 1.0, 2.0).with_scale(Vec3::new(-2.0, 3.0, 1.0)),));
        let e = world.spawn((Transform::IDENTITY,));
        world.set_parent(e, Some(parent)).unwrap();
        let mut collider = Collider2d {
            offset: Vec2::new(1.0, 2.0),
            shape: ColliderShape2d::Polygon,
            points: vec![Vec2::X, Vec2::Y, Vec2::ONE, Vec2::ZERO, Vec2::splat(0.5)],
            ..Default::default()
        };
        let outline = collider.world_outline(&world, e).unwrap();
        assert_eq!(outline.vertices().len(), 4);
        for p in [Vec2::new(1.0, 7.0), Vec2::new(-1.0, 10.0)] {
            assert!(outline.vertices().iter().any(|&v| v.abs_diff_eq(p, 0.001)));
        }
        collider.points.fill(Vec2::ONE);
        assert!(collider.world_outline(&world, e).is_none());
        collider.shape = ColliderShape2d::Capsule;
        let outline = collider.world_outline(&world, e).unwrap();
        assert_eq!(outline.radius, 1.5);
        assert!(outline.vertices()[0].abs_diff_eq(Vec2::new(1.0, 8.5), 0.001));
        assert!(outline.vertices()[1].abs_diff_eq(Vec2::new(1.0, 5.5), 0.001));
        collider.shape = ColliderShape2d::Circle;
        let outline = collider.world_outline(&world, e).unwrap();
        assert_eq!(outline.radius, 1.5);
        assert!(outline.vertices()[0].abs_diff_eq(Vec2::new(1.0, 7.0), 0.001));
        world.insert(parent, Disabled::default());
        assert!(collider.world_outline(&world, e).is_none());
    }

    #[test]
    fn saved_2d_colliders_and_bodies_simulate_under_a_parent() {
        let mut scene = World::new();
        let parent = scene.spawn((
            SceneId::new(),
            Name::new("Parent"),
            Transform::from_xyz(3.0, 0.0, 8.0),
        ));
        scene.spawn((
            SceneId::new(),
            Name::new("Ground"),
            Transform::from_xyz(0.0, -0.5, 0.0),
            Collider2d {
                shape: ColliderShape2d::Polygon,
                points: vec![
                    Vec2::new(-8.0, -0.5),
                    Vec2::new(8.0, -0.5),
                    Vec2::new(8.0, 0.5),
                    Vec2::new(-8.0, 0.5),
                ],
                ..Collider2d::default()
            },
        ));
        scene.spawn((
            SceneId::new(),
            Name::new("Gate"),
            Transform::from_xyz(3.0, 1.0, 0.0),
            Collider2d {
                offset: Vec2::new(0.75, 0.25),
                sensor: true,
                ..Collider2d::default()
            },
        ));
        let sprite = scene.spawn((
            SceneId::new(),
            Name::new("Crate"),
            Transform::from_xyz(0.0, 3.0, 2.0),
            Collider2d::default(),
            Body2d::default(),
        ));
        scene.set_parent(sprite, Some(parent)).unwrap();
        let registry = SceneRegistry::from_program();
        let mut text = String::new();
        engine_scene::save_with(
            &mut scene,
            &registry,
            &engine_scene::SaveOptions::default(),
            &mut text,
        )
        .unwrap();
        let mut world = World::new();
        let loaded = engine_scene::load(&mut world, &registry, &text).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let sprite = engine_scene::find_named(&mut world, "Crate").unwrap();
        let floor = engine_scene::find_named(&mut world, "Ground").unwrap();
        let gate = engine_scene::find_named(&mut world, "Gate").unwrap();
        let floor_collider = world.get::<Collider2d>(floor).unwrap();
        assert!(!floor_collider.sensor);
        assert_eq!(floor_collider.offset, Vec2::ZERO);
        let gate_collider = world.get::<Collider2d>(gate).unwrap();
        assert!(gate_collider.sensor);
        assert_eq!(gate_collider.offset, Vec2::new(0.75, 0.25));
        let mut physics = ScenePhysics2d::new(&mut world, Vec2::new(0.0, -10.0));
        for _ in 0..180 {
            physics.step(&mut world, 1.0 / 60.0);
        }
        let at = world.get::<Transform>(sprite).unwrap().translation;
        assert!((at.y - 0.5).abs() < 0.03, "{at:?}");
        assert_eq!(at.z, 2.0);
        let body = physics.body_of(sprite).unwrap();
        let pose = physics.backend().transform(body).unwrap();
        assert!((pose.position.x - 3.0).abs() < 0.01, "{pose:?}");
        world.insert(floor, Disabled::default());
        for _ in 0..30 {
            physics.step(&mut world, 1.0 / 60.0);
        }
        assert!(physics.body_of(floor).is_none());
        assert!(world.get::<Transform>(sprite).unwrap().translation.y < 0.0);
    }

    #[test]
    fn a_scene_sensor_notifies_both_scripts_once_and_reports_a_despawned_visitor() {
        let root = std::env::temp_dir().join(format!(
            "ofelia-physics2d-sensor-{}",
            engine_scene::AssetId::new()
        ));
        let folder = root.join("scripts");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("gate.luau"),
            r#"local Gate = component("Gate2d", {})
local zero = vector.create(0, 0, 0)

function Gate.on_touch(self, other, point, normal)
    local gate = world.find("Gate")
    local expected = if self.entity == gate then world.find("Visitor") else gate
    assert(other == expected and other ~= nil and point == zero and normal == zero)
    local witness = world.find("Witness").Transform
    witness.translation += vector.create(1, 0, 0)
end

function Gate.on_untouch(self, other)
    local witness = world.find("Witness").Transform
    witness.translation += if other == nil then vector.create(0, 0, 1) else vector.create(0, 1, 0)
end

return Gate
"#,
        )
        .unwrap();
        let mut world = World::new();
        let sensor = world.spawn((
            Name::new("Gate"),
            Transform::IDENTITY,
            Collider2d {
                shape: ColliderShape2d::Polygon,
                offset: Vec2::new(3.0, 0.0),
                points: vec![
                    Vec2::NEG_ONE,
                    Vec2::new(1.0, -1.0),
                    Vec2::ONE,
                    Vec2::new(-1.0, 1.0),
                ],
                sensor: true,
                ..Collider2d::default()
            },
        ));
        let visitor = world.spawn((
            Name::new("Visitor"),
            Transform::from_xyz(3.0, 0.0, 0.0),
            Body2d::default(),
            Collider2d::default(),
        ));
        let witness = world.spawn((Name::new("Witness"), Transform::IDENTITY));
        let mut scripts = crate::scripts::Scripts::load(&mut world, &root, &folder).unwrap();
        assert!(scripts.add(&mut world, sensor, "Gate2d"));
        assert!(scripts.add(&mut world, visitor, "Gate2d"));
        let mut physics = ScenePhysics2d::new(&mut world, Vec2::ZERO);
        let dt = 1.0 / 60.0;
        let entered = SensorEvent2d {
            sensor,
            visitor,
            began: true,
        };
        let left = SensorEvent2d {
            began: false,
            ..entered
        };
        let witness_at = |world: &World| world.get::<Transform>(witness).unwrap().translation;

        physics.step(&mut world, dt);
        assert_eq!(
            world.resource::<SensorEvents2d>().unwrap().events(),
            &[entered]
        );
        assert_eq!(witness_at(&world), Vec3::ZERO);
        scripts.tick(&mut world, dt);
        scripts.tick(&mut world, dt);
        assert_eq!(witness_at(&world), Vec3::new(2.0, 0.0, 0.0));

        world.get_mut::<Collider2d>(visitor).unwrap().half_extents = Vec2::splat(0.25);
        physics.step(&mut world, dt);
        assert_eq!(
            world.resource::<SensorEvents2d>().unwrap().events(),
            &[left, entered]
        );
        scripts.tick(&mut world, dt);
        assert_eq!(witness_at(&world), Vec3::new(4.0, 2.0, 0.0));

        assert!(world.despawn(visitor));
        world.spawn((Name::new("Replacement"), Transform::IDENTITY));
        physics.step(&mut world, dt);
        assert_eq!(
            world.resource::<SensorEvents2d>().unwrap().events(),
            &[left]
        );
        scripts.tick(&mut world, dt);
        scripts.tick(&mut world, dt);
        assert_eq!(witness_at(&world), Vec3::new(4.0, 2.0, 1.0));
        physics.step(&mut world, dt);
        assert!(
            world
                .resource::<SensorEvents2d>()
                .unwrap()
                .events()
                .is_empty()
        );

        std::fs::remove_file(folder.join("gate.luau")).unwrap();
        std::fs::remove_dir(folder).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn local_collider_offsets_follow_the_world_basis_and_leave_body_origins() {
        let cases = [
            (ColliderShape2d::Box, 0.0),
            (ColliderShape2d::Box, 0.4),
            (ColliderShape2d::Circle, 0.4),
            (ColliderShape2d::Capsule, 0.4),
            (ColliderShape2d::Polygon, 0.4),
        ];
        let offset = Vec2::new(1.75, 1.5);
        let dt = 1.0 / 60.0;
        for (shape, angle) in cases {
            let mut world = World::new();
            let parent_transform = Transform::from_xyz(3.0, 1.0, 1.0)
                .with_rotation(Quat::from_rotation_z(0.6))
                .with_scale(Vec3::new(2.0, 0.7, 1.0));
            let local = Transform::from_xyz(0.5, -1.0, 4.0)
                .with_rotation(Quat::from_rotation_z(angle))
                .with_scale(Vec3::new(-1.0, 1.1, 1.0));
            let parent = world.spawn((parent_transform,));
            let entity = world.spawn((
                local,
                Collider2d {
                    shape,
                    offset,
                    half_extents: Vec2::splat(0.3),
                    radius: 0.25,
                    half_length: 0.25,
                    points: vec![Vec2::NEG_ONE, Vec2::X, Vec2::ONE, Vec2::NEG_X],
                    ..Collider2d::default()
                },
            ));
            world.set_parent(entity, Some(parent)).unwrap();
            let placed = parent_transform.to_affine() * local.to_affine();
            let origin = placed.transform_point3(Vec3::ZERO).truncate();
            let center = placed.transform_point3(offset.extend(0.0)).truncate();
            let hits_at = |physics: &ScenePhysics2d, center: Vec2| {
                let mut hits = Vec::new();
                physics.backend().overlap_shape(
                    Shape::Circle { radius: 0.04 },
                    center,
                    0.0,
                    engine_physics2d::QueryFilter2d::default(),
                    &mut hits,
                );
                hits
            };

            let mut physics = ScenePhysics2d::new(&mut world, Vec2::ZERO);
            physics.step(&mut world, dt);
            let body = physics.body_of(entity).unwrap();
            let pose = physics.backend().transform(body).unwrap();
            assert!(pose.position.abs_diff_eq(origin, 0.001), "{pose:?}");
            assert_eq!(hits_at(&physics, center), [body], "{shape:?}");
            assert!(hits_at(&physics, origin).is_empty(), "{shape:?}");

            world.get_mut::<Collider2d>(entity).unwrap().offset = Vec2::ZERO;
            physics.step(&mut world, dt);
            let moved = physics.body_of(entity).unwrap();
            assert_ne!(body, moved);
            assert_eq!(hits_at(&physics, origin), [moved], "{shape:?}");
            assert!(hits_at(&physics, center).is_empty(), "{shape:?}");
        }
    }

    #[test]
    fn luau_can_change_the_motion_and_collider_of_a_scene_body() {
        let root = std::env::temp_dir().join(format!(
            "ofelia-physics2d-luau-{}",
            engine_scene::AssetId::new()
        ));
        let folder = root.join("scripts");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("release.luau"),
            r#"local Release = component("Release2d", {})
function Release.on_tick(self)
    self.Body2d.motion = "Dynamic"
    self.Collider2d.shape = "Circle"
    self.Collider2d.radius = 0.25
    self.Collider2d.offset = vector.create(1.0, -0.5, 0)
end
return Release
"#,
        )
        .unwrap();
        let mut world = World::new();
        let entity = world.spawn((
            Transform::from_xyz(0.0, 2.0, 1.0),
            Body2d {
                motion: Motion2d::Static,
            },
            Collider2d::default(),
        ));
        let mut scripts = crate::scripts::Scripts::load(&mut world, &root, &folder).unwrap();
        assert!(scripts.add(&mut world, entity, "Release2d"));
        let dt = 1.0 / 60.0;
        let mut physics = ScenePhysics2d::new(&mut world, Vec2::new(0.0, -10.0));
        physics.step(&mut world, dt);
        let before = physics.body_of(entity).unwrap();
        scripts.tick(&mut world, dt);
        assert_eq!(
            world.get::<Body2d>(entity).unwrap().motion,
            Motion2d::Dynamic
        );
        let collider = world.get::<Collider2d>(entity).unwrap();
        assert_eq!(collider.shape, ColliderShape2d::Circle);
        assert_eq!(collider.radius, 0.25);
        assert_eq!(collider.offset, Vec2::new(1.0, -0.5));
        physics.step(&mut world, dt);
        assert_ne!(physics.body_of(entity), Some(before));
        assert!(world.get::<Transform>(entity).unwrap().translation.y < 2.0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
