//! Shared blockout scene model and group evaluation (ADR 0110).
use engine_brush::{Plane, Shape};
use engine_core::math::{DMat3, DVec3, Mat3, Vec3};
use engine_ecs::{Entity, Transform, World};
use engine_reflect::Reflect;
use engine_scene::AssetRef;
use std::collections::HashMap;

mod cook;
pub use cook::{Cooked, KIND, group_key};
/// A grid unit in metres: brushes' planes are held on a 1 mm grid.
pub const UNIT: f64 = 0.001;

/// How far each polygon grows in its plane, in grid units, so T-junctions show no cracks.
pub const GROW: f64 = 0.05;

/// What a brush does to what the brushes before it in its group made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum BrushOp {
    /// Adds itself.
    #[default]
    Add,
    /// Takes itself out.
    Cut,
    /// Keeps only what lies inside it.
    Intersect,
}

/// What a brush is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum BrushShape {
    /// A box.
    #[default]
    Box,
    /// A ramp rising towards +z.
    Wedge,
    /// Stairs rising towards +z, [`Brush::segments`] steps.
    Stairs,
    /// A prism around y, [`Brush::segments`] sides.
    Cylinder,
    /// A polyhedron of [`Brush::segments`] sides around y and half as many rings.
    Sphere,
    /// A cone of [`Brush::segments`] sides around y, its top [`Brush::top`] of its base (0:
    /// pointed).
    Cone,
    /// A ring lying on its base of [`Brush::segments`] convex parts, its tube of half as many
    /// sides: the size's x and z its outer diameters, its y the tube's.
    Torus,
    /// The planes in [`Brush::planes`] (a brush whose faces were edited).
    Planes,
}

/// A plane of an edited brush: `normal · x = offset` in millimetres of the brush's own
/// space, the brush behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
pub struct BrushPlane {
    /// The convex part it bounds.
    pub part: u32,
    /// Its normal, whole numbers.
    pub normal: [i32; 3],
    /// Its offset.
    pub offset: i64,
}

/// A blockout brush (ADR 0110): convex parts that add to, cut out of or intersect what the
/// brushes before it in its [`BrushGroup`] made. Its origin is its base's middle; its
/// placement is its entity's transform.
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct Brush {
    /// What it does.
    pub op: BrushOp,
    /// What it is.
    pub shape: BrushShape,
    /// Its size along x, y (its height) and z, metres.
    pub size: Vec3,
    /// Stairs' steps; the sides of cylinders, cones, spheres and tori.
    pub segments: u32,
    /// A cone's top, as a share of its base: 0 a point, between 0 and 1 truncated.
    #[reflect(min = 0.0, max = 1.0)]
    pub top: f32,
    /// A room's walls, metres thick; 0 a solid brush. A room's size is its inside, its
    /// walls stand around it, and rooms open into each other where one's inside overlaps
    /// another's walls, whatever their order (team decision, 2026-10-21). Only an adding
    /// brush is a room.
    #[reflect(min = 0.0)]
    pub hollow: f32,
    /// Its planes when [`BrushShape::Planes`].
    pub planes: Vec<BrushPlane>,
    /// Physics collides with it (made with the colliders, a later step).
    pub collides: bool,
    /// Its color, linear.
    #[reflect(hint = "color")]
    pub tint: [f32; 4],
}
engine_ecs::reflect_component!(Brush);

impl Default for Brush {
    /// A 2 m cube adding itself, light grey.
    fn default() -> Self {
        Self::new(BrushShape::Box, Vec3::splat(2.0))
    }
}

impl Brush {
    /// An adding brush of `shape` and `size` (metres): stairs of 8 steps, cylinders and
    /// cones of 16 sides, spheres of 12, tori of 24; cones pointed.
    pub fn new(shape: BrushShape, size: Vec3) -> Self {
        Self {
            op: BrushOp::Add,
            shape,
            size,
            segments: match shape {
                BrushShape::Stairs => 8,
                BrushShape::Cylinder | BrushShape::Cone => 16,
                BrushShape::Sphere => 12,
                BrushShape::Torus => 24,
                _ => 0,
            },
            top: 0.0,
            hollow: 0.0,
            planes: Vec::new(),
            collides: true,
            tint: [0.72, 0.72, 0.72, 1.0],
        }
    }

    /// The same doing `op`.
    pub fn with_op(self, op: BrushOp) -> Self {
        Self { op, ..self }
    }

    /// The same with its top `top` of its base (a cone: truncated).
    pub fn with_top(self, top: f32) -> Self {
        Self { top, ..self }
    }

    /// The same as a room with walls `hollow` metres thick (0: solid).
    pub fn with_hollow(self, hollow: f32) -> Self {
        Self { hollow, ..self }
    }

    /// Whether it is a room: adding, with walls.
    pub fn is_room(&self) -> bool {
        self.walls().is_some()
    }

    /// Its convex parts' planes in its own grid (millimetres): a room's walls, its shape's
    /// planes moved out by their thickness; none when its size is not positive or out of
    /// bounds.
    pub fn parts(&self) -> Vec<Vec<Plane>> {
        let parts = self.shape_parts();
        match self.walls() {
            Some(by) => engine_brush::shape::grown(&parts, by).unwrap_or_default(),
            None => parts,
        }
    }

    /// A room's inside in its own grid: its shape at its size; none for a solid brush.
    pub fn inside(&self) -> Vec<Vec<Plane>> {
        if self.is_room() {
            self.shape_parts()
        } else {
            Vec::new()
        }
    }

    /// A room's walls' thickness in its grid.
    fn walls(&self) -> Option<i64> {
        let by = (f64::from(self.hollow) / UNIT).round() as i64;
        (by > 0 && self.op == BrushOp::Add).then_some(by)
    }

    /// Its shape's convex parts at its size, in its own grid.
    fn shape_parts(&self) -> Vec<Vec<Plane>> {
        let size =
            [self.size.x, self.size.y, self.size.z].map(|s| (f64::from(s) / UNIT).round() as i64);
        let shape = match self.shape {
            BrushShape::Box => Shape::Box,
            BrushShape::Wedge => Shape::Wedge,
            BrushShape::Stairs => Shape::Stairs(self.segments),
            BrushShape::Cylinder => Shape::Cylinder(self.segments),
            BrushShape::Sphere => Shape::Sphere(self.segments),
            BrushShape::Cone => Shape::Cone(
                self.segments,
                (self.top.clamp(0.0, 1.0) * 1000.0).round() as u32,
            ),
            BrushShape::Torus => Shape::Torus(self.segments, (self.segments / 2).max(4)),
            BrushShape::Planes => {
                let count = self.planes.iter().map(|p| p.part + 1).max().unwrap_or(0);
                return (0..count)
                    .map(|k| {
                        self.planes
                            .iter()
                            .filter(|p| p.part == k)
                            .filter_map(|p| Plane::new(p.normal.map(i64::from), p.offset))
                            .collect()
                    })
                    .collect();
            }
        };
        engine_brush::shape::parts(shape, size).unwrap_or_default()
    }
}

/// A group of brushes (ADR 0110, Godot's `CSGCombiner3D`): its descendant brushes act on
/// each other in the tree's order; brushes of other groups do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
pub struct BrushGroup {
    /// The glTF file the group was baked into (the editor's Blockout: Bake to Mesh, ADR
    /// 0110 E2b-6), `none` while it is live: models of the file's parts draw it, and its
    /// brushes, not drawn, still collide and still make its navigation.
    pub baked: AssetRef,
}

impl BrushGroup {
    /// Whether the group was baked into a file.
    pub fn is_baked(&self) -> bool {
        !self.baked.is_none()
    }
}
engine_ecs::reflect_component!(BrushGroup);

/// What made a brush's planes in its group: its component and its placement there.
#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    /// The authored component.
    pub brush: Brush,
    /// Brush to group linear transform.
    pub linear: [f32; 9],
    /// Group grid translation.
    pub offset: [f32; 3],
}

/// The group brush `e` belongs to: its nearest ancestor with a [`BrushGroup`], or itself.
pub fn group_of(world: &World, e: Entity) -> Entity {
    let mut at = world.parent(e);
    while let Some(p) = at {
        if world.get::<BrushGroup>(p).is_some() {
            return p;
        }
        at = world.parent(p);
    }
    e
}

/// The brushes below `e` in the tree's order, not those of groups within it.
pub fn collect(
    world: &World,
    e: Entity,
    out: &mut Vec<Entity>,
    inactive: fn(&World, Entity) -> bool,
) {
    for child in world.children(e) {
        if world.get::<BrushGroup>(child).is_some() {
            continue;
        }
        if world.get::<Brush>(child).is_some() && !inactive(world, child) {
            out.push(child);
        }
        collect(world, child, out, inactive);
    }
}

/// For each of a group's brushes `entities` (in the tree's order), the place among them of
/// the brush it is below, nearest: its children act on that one first.
pub fn hosts_of(world: &World, entities: &[Entity]) -> Vec<Option<usize>> {
    let place: HashMap<Entity, usize> = entities.iter().enumerate().map(|(i, &e)| (e, i)).collect();
    entities
        .iter()
        .map(|&e| {
            let mut at = world.parent(e);
            while let Some(p) = at {
                if world.get::<BrushGroup>(p).is_some() {
                    return None;
                }
                if let Some(&k) = place.get(&p) {
                    return Some(k);
                }
                at = world.parent(p);
            }
            None
        })
        .collect()
}

/// What each host's children made of it, as [`operands`] keeps it.
pub type Made = Vec<Option<Vec<engine_brush::Solid>>>;

/// A group's brushes as its evaluation takes them (ADR 0110's nesting), and what each
/// host's children made of it: a brush with child brushes is what they make of it
/// ([`engine_brush::combine`], its op kept), each child, combined into it, an empty brush
/// in its own place. `own` are the brushes' own; with `reuse` (the brushes touched, what the
/// hosts were made of before), a host above none of them keeps what it was made of.
pub fn operands(
    own: &[engine_brush::Brush],
    hosts: &[Option<usize>],
    reuse: Option<(&[bool], &Made)>,
    planes: &engine_brush::Planes,
) -> (Vec<engine_brush::Brush>, Made) {
    let n = own.len();
    let mut kids: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, &h) in hosts.iter().enumerate() {
        if let Some(h) = h {
            kids[h].push(i);
        }
    }
    // What changed, up to the hosts it is below.
    let mut stale = vec![reuse.is_none(); n];
    if let Some((touched, _)) = reuse {
        for (i, &t) in touched.iter().enumerate() {
            let mut at = t.then_some(i);
            while let Some(k) = at {
                stale[k] = true;
                at = hosts[k];
            }
        }
    }
    let mut made: Made = vec![None; n];
    // A host's children come after it in the tree's order: from the last, each host's
    // children are made before it.
    for i in (0..n).rev() {
        if kids[i].is_empty() {
            continue;
        }
        if !stale[i]
            && let Some((_, before)) = reuse
        {
            made[i].clone_from(&before[i]);
            continue;
        }
        let mut level = Vec::with_capacity(kids[i].len() + 1);
        let mut owners = Vec::with_capacity(kids[i].len() + 1);
        level.push(own[i].clone());
        owners.push(i as u32);
        for &k in &kids[i] {
            level.push(engine_brush::Brush {
                made: made[k].clone(),
                ..own[k].clone()
            });
            owners.push(k as u32);
        }
        made[i] = Some(engine_brush::combine(&level, &owners, planes).0);
    }
    let operands = (0..n)
        .map(|i| match hosts[i] {
            Some(_) => engine_brush::Brush::default(),
            None => engine_brush::Brush {
                made: made[i].clone(),
                ..own[i].clone()
            },
        })
        .collect();
    (operands, made)
}

/// What makes brush `e`'s planes in group `group`: its component, and its transforms up to
/// the group, in millimetres.
pub fn input(world: &World, group: Entity, e: Entity) -> Input {
    let local = |x: Entity| {
        world
            .get::<Transform>(x)
            .map_or(engine_core::math::Affine3A::IDENTITY, Transform::to_affine)
    };
    let mut m = local(e);
    let mut at = world.parent(e);
    while let Some(p) = at {
        if p == group || group == e {
            break;
        }
        m = local(p) * m;
        at = world.parent(p);
    }
    if group == e {
        m = engine_core::math::Affine3A::IDENTITY;
    }
    Input {
        brush: world.get::<Brush>(e).cloned().unwrap_or_default(),
        linear: Mat3::from(m.matrix3).to_cols_array(),
        offset: (Vec3::from(m.translation) / UNIT as f32).to_array(),
    }
}

/// The brush as its group's evaluation takes it: its parts' planes in the group's grid.
pub fn to_brush(input: &Input, planes: &mut engine_brush::Planes) -> engine_brush::Brush {
    let linear: DMat3 = Mat3::from_cols_array(&input.linear).as_dmat3();
    let offset: DVec3 = Vec3::from_array(input.offset).as_dvec3();
    let mut placed = |parts: Vec<Vec<Plane>>| -> Vec<Vec<engine_brush::PlaneId>> {
        parts
            .into_iter()
            .filter_map(|part| {
                part.iter()
                    .map(|p| p.transformed(linear, offset).map(|q| planes.add(q)))
                    .collect::<Option<Vec<_>>>()
            })
            .collect()
    };
    let parts = placed(input.brush.parts());
    let inside = placed(input.brush.inside());
    engine_brush::Brush {
        op: match input.brush.op {
            BrushOp::Add => engine_brush::Op::Add,
            BrushOp::Cut => engine_brush::Op::Cut,
            BrushOp::Intersect => engine_brush::Op::Intersect,
        },
        parts,
        inside,
        made: None,
    }
}
