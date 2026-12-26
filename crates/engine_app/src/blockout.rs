//! Blockout brushes in the player (ADR 0110): a scene's [`Brush`] entities, grouped by
//! their nearest [`BrushGroup`] ancestor and evaluated in the tree's order, each drawn as
//! a mesh of the polygons it owns with a grid texture of its tint.
//!
//! ```text
//! [entity 1d3c…]
//! Name = "Blockout"
//! BrushGroup.baked = none
//!
//! [entity 6a0e…]
//! Parent = @1d3c…
//! Brush.op = Cut
//! Brush.shape = Box
//! Brush.size = [1, 2.1, 0.4]
//! ```
//!
//! The player keeps one [`engine_brush::Group`] per group, in its frame's presentation
//! step (where models turn into renderers): only the brushes whose component, place in the
//! tree or placement within the group changed are evaluated again, and only the brushes
//! whose polygons that changed get new meshes. A brush with no group acts on nothing but
//! itself.
//!
//! A brush's child brushes act on it first (ADR 0110's nesting, Godot's rule): they are
//! combined into it in the tree's order ([`engine_brush::combine`]), and what they make of
//! it acts in its place with its op. A window cut below a wall cuts that wall only.

pub use engine_blockout::{Brush, BrushGroup, BrushOp, BrushPlane, BrushShape};
use engine_blockout::{Cooked, GROW, Input, UNIT, group_of, hosts_of, input, operands, to_brush};
use engine_brush::{Group, Triangles, triangles};
use engine_core::math::{Affine3A, Mat3, Vec3};
use engine_ecs::{
    Changed, Entity, GlobalTransform, Parent, QueryState, Transform, With, Without, World,
};

use engine_render::material::{MaterialDesc, MaterialId, MaterialTable, TextureRef};
use engine_render::mesh::{GeometryPool, MeshData, MeshId};
use engine_render::texture_pool::{TextureFormat, TextureId, TextureLevels, TexturePool};
use engine_rhi::{Allocator, Device};
use engine_runtime::MeshRenderer;

use std::collections::{HashMap, HashSet};

/// One brush's share of a group's surface, for baking it (ADR 0110 E2b-6): its triangles
/// in the group's space, metres, with the grid's texture coordinates (metres too) and the
/// brush's tint.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BakedBrush {
    /// Its tint, linear.
    pub tint: [f32; 4],
    /// Corners.
    pub positions: Vec<[f32; 3]>,
    /// Unit normals, one per corner.
    pub normals: Vec<[f32; 3]>,
    /// Texture coordinates: metres along the face's projection, as the grid is drawn.
    pub uvs: Vec<[f32; 2]>,
    /// Corners of the triangles, counter-clockwise from in front.
    pub indices: Vec<u32>,
}

/// The blockout's grid as a PNG: a metre's cell 256 px wide, dark lines on its edges and
/// lighter ones every 25 cm (sRGB). What a baked group's materials show.
pub fn grid_png() -> Vec<u8> {
    let t = grid_texture();
    engine_render::png::encode_png(
        t.width,
        t.height,
        engine_render::png::PngFormat::Rgba,
        &t.levels[0],
    )
    .unwrap_or_default()
}

/// Marks the entities whose `MeshRenderer` the blockout made, so it goes with the brush.
#[derive(Debug, Clone, Copy, Default)]
struct FromBrush;
engine_ecs::component!(FromBrush);

#[derive(Debug, Default)]
struct GroupState {
    group: Group,
    cooked: Option<Cooked>,
    entities: Vec<Entity>,
    inputs: Vec<Input>,
    /// For each brush, the place of the brush it is below, nearest: its host.
    hosts: Vec<Option<usize>>,
    /// Each brush as its own planes make it, before its children act on it, and what a
    /// host's children made of it.
    own: Vec<engine_brush::Brush>,
    made: Vec<Option<Vec<engine_brush::Solid>>>,
    /// Changes whenever its pieces may have: what colliders made from it follow.
    epoch: u64,
    /// Baked: its brushes' meshes are not drawn.
    baked: bool,
}

impl GroupState {
    fn mesh<'a>(
        &'a self,
        index: usize,
        polygons: &mut Vec<(engine_brush::Owner, engine_brush::Polygon)>,
        scratch: &'a mut Triangles,
    ) -> &'a Triangles {
        if let Some(data) = &self.cooked {
            return &data.meshes[index];
        }
        self.group.polygons_of(index, polygons);
        scratch.clear();
        triangles(
            polygons.iter().map(|(_, p)| p),
            self.group.planes(),
            GROW,
            UNIT,
            scratch,
        );
        scratch
    }
}

type Brushes = QueryState<Entity, With<Brush>>;
type ChangedBrushes = QueryState<Entity, Changed<Brush>>;
type ChangedGroups = QueryState<Entity, Changed<BrushGroup>>;
type Moved = QueryState<Entity, (With<Brush>, Changed<Transform>)>;
type MovedParents = QueryState<Entity, (With<engine_ecs::Children>, Changed<Transform>)>;
type Reparented = QueryState<Entity, Changed<Parent>>;
type Orphans = QueryState<Entity, (With<FromBrush>, Without<Brush>)>;

type Tint = [u32; 4];

/// Live meshes and meshes still drawn by the last extraction both own references.
#[derive(Default)]
struct BrushMaterials(HashMap<Tint, (MaterialId, usize)>);

impl BrushMaterials {
    fn acquire(
        &mut self,
        table: &mut MaterialTable,
        tint: Tint,
        grid: Option<TextureId>,
    ) -> MaterialId {
        let (id, users) = self
            .0
            .entry(tint)
            .or_insert_with(|| (table.add(material(tint, grid)), 0));
        *users += 1;
        *id
    }

    fn release(&mut self, table: &mut MaterialTable, tint: Tint) {
        if let std::collections::hash_map::Entry::Occupied(mut entry) = self.0.entry(tint) {
            let (_, users) = entry.get_mut();
            *users -= 1;
            if *users == 0 {
                table.remove(entry.remove().0);
            }
        }
    }
}

/// The player's blockout: every group evaluated, every brush's mesh.
#[derive(Default)]
pub struct Blockout {
    groups: HashMap<Entity, GroupState>,
    /// Each brush's group and place in it.
    places: HashMap<Entity, (Entity, usize)>,
    meshes: HashMap<Entity, (MeshId, Tint)>,
    /// Meshes made again or dropped: the scene's instances draw them until it is next
    /// extracted (a tick), so they are freed in the first [`Self::sync`] after that.
    retired: Vec<(MeshId, Tint)>,
    materials: BrushMaterials,
    grid: Option<TextureId>,
    /// The grid could not be made: not tried again, the brushes stay plain.
    grid_failed: bool,
    count: usize,
    /// The world's `ActivityEpoch` when last looked at: brushes turned off or on.
    activity: u64,
    queries: Option<Queries>,
    triangles: Triangles,
    polygons: Vec<(engine_brush::Owner, engine_brush::Polygon)>,
    /// The groups' epochs so far.
    epochs: u64,
}

struct Queries {
    brushes: Brushes,
    changed: ChangedBrushes,
    groups: ChangedGroups,
    moved: Moved,
    moved_parents: MovedParents,
    reparented: Reparented,
    orphans: Orphans,
}

impl Blockout {
    /// No brushes yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// How many brushes have a mesh.
    pub fn meshes(&self) -> usize {
        self.meshes.len()
    }

    /// The brush groups evaluated, each with a number that changes whenever its pieces may
    /// have (a brush in no group is a group of its own, by its entity): what colliders
    /// follow (ADR 0110).
    pub fn groups(&self) -> impl Iterator<Item = (Entity, u64)> + '_ {
        self.groups.iter().map(|(&e, s)| (e, s.epoch))
    }

    /// Number of groups currently served by the build's derived data pack.
    pub fn cooked_groups(&self) -> usize {
        self.groups.values().filter(|s| s.cooked.is_some()).count()
    }

    /// Group `group`'s colliders into `out` (cleared first): the pieces of its brushes that
    /// collide (`Brush::collides`), each the points of a convex hull in the group's space,
    /// metres.
    pub fn hulls(&self, group: Entity, out: &mut Vec<Vec<Vec3>>) {
        out.clear();
        let Some(state) = self.groups.get(&group) else {
            return;
        };
        let mut add = |mut points: Vec<Vec3>| {
            points.sort_unstable_by(|a, b| {
                a.to_array()
                    .partial_cmp(&b.to_array())
                    .unwrap_or(core::cmp::Ordering::Equal)
            });
            points.dedup();
            out.push(points);
        };
        if let Some(data) = &state.cooked {
            for piece in &data.pieces {
                add(piece.iter().flatten().copied().collect());
            }
            return;
        }
        for (b, solid) in state.group.pieces() {
            if state
                .inputs
                .get(b as usize)
                .is_some_and(|i| i.brush.collides)
            {
                add(solid
                    .corners()
                    .map(|p| (p.to_f64() * UNIT).as_vec3())
                    .collect());
            }
        }
    }

    /// Group `group`'s visible surface for baking (ADR 0110 E2b-6) into `out` (cleared
    /// first): a part per brush that shows any of it (a cut's the walls of its holes), in
    /// the group's space, as the player draws it.
    pub fn baked(&self, group: Entity, out: &mut Vec<BakedBrush>) {
        out.clear();
        let Some(state) = self.groups.get(&group) else {
            return;
        };
        let mut polygons = Vec::new();
        let mut t = Triangles::default();
        for (i, input) in state.inputs.iter().enumerate() {
            let t = state.mesh(i, &mut polygons, &mut t);
            if t.indices.is_empty() {
                continue;
            }
            out.push(BakedBrush {
                tint: input.brush.tint,
                positions: t
                    .positions
                    .iter()
                    .map(|p| (*p * UNIT).as_vec3().to_array())
                    .collect(),
                normals: t.normals.iter().map(|n| n.as_vec3().to_array()).collect(),
                uvs: t
                    .uvs
                    .iter()
                    .map(|uv| [uv[0] as f32, uv[1] as f32])
                    .collect(),
                indices: t.indices.clone(),
            });
        }
    }

    /// The visible surface of every group's colliding brushes in the world (`world` places
    /// the groups), as triangles counter-clockwise seen from outside, into `vertices` and
    /// `triangles` (cleared first): what a navigation mesh is baked from (ADR 0110). The
    /// pieces' insides stay out: Recast would find walkable islands in them.
    pub fn surface_triangles(
        &self,
        world: &World,
        vertices: &mut Vec<Vec3>,
        triangles: &mut Vec<[u32; 3]>,
    ) {
        vertices.clear();
        triangles.clear();
        for (&key, state) in &self.groups {
            let placed = world
                .get::<GlobalTransform>(key)
                .map_or(Affine3A::IDENTITY, |g| g.0);
            let mut fan = |first: u32, n: usize| {
                for i in 1..n.saturating_sub(1) as u32 {
                    triangles.push([first, first + i, first + i + 1]);
                }
            };
            if let Some(data) = &state.cooked {
                for face in &data.surface {
                    fan(vertices.len() as u32, face.len());
                    vertices.extend(face.iter().map(|&v| placed.transform_point3(v)));
                }
                continue;
            }
            state.group.for_each_polygon(|owner, polygon| {
                if !state
                    .inputs
                    .get(owner.brush as usize)
                    .is_some_and(|i| i.brush.collides)
                {
                    return;
                }
                let first = vertices.len() as u32;
                vertices.extend(
                    polygon
                        .corners
                        .iter()
                        .map(|c| placed.transform_point3((c.to_f64() * UNIT).as_vec3())),
                );
                fan(first, polygon.corners.len());
            });
        }
    }

    /// The edges of every group's colliding pieces in the world (`world` places the groups)
    /// into `out` (cleared first), each once: what the editor's overlay shows of the
    /// colliders.
    pub fn collider_edges(&self, world: &World, out: &mut Vec<[Vec3; 2]>) {
        out.clear();
        // A face's neighbour lists its edge again, backwards; equal corners land on equal
        // floats.
        let mut seen = HashSet::new();
        let bits = |p: Vec3| p.to_array().map(f32::to_bits);
        for (&key, state) in &self.groups {
            let placed = world
                .get::<GlobalTransform>(key)
                .map_or(Affine3A::IDENTITY, |g| g.0);
            let mut edge = |a: Vec3, b: Vec3| {
                let (x, y) = (bits(a), bits(b));
                if seen.insert(if x < y { (x, y) } else { (y, x) }) {
                    out.push([a, b]);
                }
            };
            if let Some(data) = &state.cooked {
                for face in data.pieces.iter().flatten() {
                    for i in 0..face.len() {
                        edge(
                            placed.transform_point3(face[i]),
                            placed.transform_point3(face[(i + 1) % face.len()]),
                        );
                    }
                }
                continue;
            }
            let at =
                |p: &engine_brush::Point| placed.transform_point3((p.to_f64() * UNIT).as_vec3());
            for (b, solid) in state.group.pieces() {
                if !state
                    .inputs
                    .get(b as usize)
                    .is_some_and(|i| i.brush.collides)
                {
                    continue;
                }
                for face in &solid.faces {
                    let c = &face.polygon.corners;
                    for i in 0..c.len() {
                        let (a, b) = (at(&c[i]), at(&c[(i + 1) % c.len()]));
                        edge(a, b);
                    }
                }
            }
        }
    }

    /// Brings the brushes' meshes in step with the world: run where models turn into
    /// renderers, after the frame's ticks; the next tick's extraction gives the scene the
    /// new meshes. `frame` is the frame's number; `extracted`: the scene was extracted this
    /// frame, so the meshes let go of before are drawn no more and are freed (after this
    /// frame).
    pub fn sync(
        &mut self,
        world: &mut World,
        geometry: &mut GeometryPool,
        materials: &mut MaterialTable,
        frame: u64,
        extracted: bool,
    ) {
        self.sync_with_pack(world, geometry, materials, frame, extracted, None);
    }

    pub(crate) fn sync_with_pack(
        &mut self,
        world: &mut World,
        geometry: &mut GeometryPool,
        materials: &mut MaterialTable,
        frame: u64,
        extracted: bool,
        pack: Option<&engine_assets::DerivedDataCache>,
    ) {
        engine_profiler::zone!("blockout::sync");
        if extracted {
            for (mesh, tint) in self.retired.drain(..) {
                geometry.remove_mesh(mesh, frame);
                self.materials.release(materials, tint);
            }
        }
        let q = self.queries.get_or_insert_with(|| Queries {
            brushes: QueryState::new(world),
            changed: QueryState::new(world),
            groups: QueryState::new(world),
            moved: QueryState::new(world),
            moved_parents: QueryState::new(world),
            reparented: QueryState::new(world),
            orphans: QueryState::new(world),
        });
        let count = q.brushes.iter_readonly(world).count();
        // No brushes, and none before: nothing to look at (a scene without brushes pays
        // for this count only). The other queries report what they missed when brushes
        // come: everything, so the first scan takes it all.
        if count == 0 && self.count == 0 {
            return;
        }
        // Every query runs, so that each forgets what it reported.
        let changed = [
            q.changed.iter_readonly(world).count(),
            q.groups.iter_readonly(world).count(),
            q.moved.iter_readonly(world).count(),
            q.moved_parents.iter_readonly(world).count(),
            q.reparented.iter_readonly(world).count(),
        ];
        let orphans: Vec<Entity> = q.orphans.iter_readonly(world).collect();
        for e in orphans {
            world.remove::<FromBrush>(e);
            world.remove::<MeshRenderer>(e);
        }
        let activity = world
            .resource::<engine_runtime::ActivityEpoch>()
            .map_or(0, |a| a.0);
        if count == self.count && changed.iter().all(|&c| c == 0) && activity == self.activity {
            return;
        }
        self.count = count;
        self.activity = activity;
        // A brush that is off (disabled, or below a disabled entity) acts on nothing.
        let all: Vec<Entity> = q
            .brushes
            .iter_readonly(world)
            .filter(|&e| !engine_runtime::is_inactive(world, e))
            .collect();
        self.scan(world, &all, geometry, materials, pack);
    }

    /// Makes the grid texture, once a brush is drawn, and puts it on the brushes'
    /// materials. Run where the device and the texture pool are at hand.
    pub fn make_grid(
        &mut self,
        device: &Device,
        allocator: &mut Allocator,
        textures: &mut TexturePool,
        materials: &mut MaterialTable,
    ) {
        if self.grid.is_some() || self.grid_failed || self.materials.0.is_empty() {
            return;
        }
        match textures.add(device, allocator, grid_texture()) {
            Ok(id) => {
                self.grid = Some(id);
                for (&tint, &(m, _)) in &self.materials.0 {
                    materials.set(m, material(tint, self.grid));
                }
            }
            Err(e) => {
                log::warn!(target: "engine_app::blockout", "the blockout grid texture: {e:?}");
                self.grid_failed = true;
            }
        }
    }

    fn scan(
        &mut self,
        world: &mut World,
        all: &[Entity],
        geometry: &mut GeometryPool,
        materials: &mut MaterialTable,
        pack: Option<&engine_assets::DerivedDataCache>,
    ) {
        engine_profiler::zone!("blockout::scan");
        // The groups and their brushes in the tree's order.
        let mut keys: Vec<Entity> = all.iter().map(|&e| group_of(world, e)).collect();
        keys.sort_unstable_by_key(|e| e.to_bits());
        keys.dedup();
        let mut seen = Vec::with_capacity(keys.len());
        let mut changed_entities: Vec<Entity> = Vec::new();
        for key in keys {
            let mut entities = Vec::new();
            if world.get::<BrushGroup>(key).is_some() {
                engine_blockout::collect(world, key, &mut entities, engine_runtime::is_inactive);
            } else {
                entities.push(key);
            }
            let inputs: Vec<Input> = entities.iter().map(|&e| input(world, key, e)).collect();
            let hosts = hosts_of(world, &entities);
            let state = self.groups.entry(key).or_default();
            let structure = state.entities != entities || state.hosts != hosts;
            // Tint does not affect the hulls or surface. Keep the decoded group.
            if !structure {
                for (i, (old, new)) in state.inputs.iter_mut().zip(&inputs).enumerate() {
                    if old.brush.tint != new.brush.tint {
                        old.brush.tint = new.brush.tint;
                        changed_entities.push(entities[i]);
                    }
                }
            }
            let mut redone = structure || (state.cooked.is_some() && state.inputs != inputs);
            if redone {
                // A structural edit or a changed packed group can also make a previously
                // visible brush empty. A new parent may already have claimed it.
                changed_entities.extend_from_slice(&state.entities);
                changed_entities.extend_from_slice(&entities);
                for e in &state.entities {
                    if self.places.get(e).is_some_and(|p| p.0 == key) {
                        self.places.remove(e);
                    }
                }
                state.group = Group::new();
                state.cooked = pack.and_then(|cache| {
                    let id = engine_blockout::group_key(&inputs, &hosts);
                    let bytes = cache.get(id, engine_blockout::KIND)?;
                    Cooked::decode(&bytes, id, inputs.len())
                });
                state.own.clear();
                state.made.clear();
                if state.cooked.is_none() {
                    state.own = inputs
                        .iter()
                        .map(|i| to_brush(i, state.group.planes_mut()))
                        .collect();
                    let (brushes, made) = operands(&state.own, &hosts, None, state.group.planes());
                    state.group.rebuild(brushes);
                    state.made = made;
                }
                for (i, &e) in entities.iter().enumerate() {
                    self.places.insert(e, (key, i));
                }
                state.entities = entities;
                state.inputs = inputs;
                state.hosts = hosts;
            } else if state.cooked.is_none() {
                let mut touched = vec![false; inputs.len()];
                for (i, input) in inputs.into_iter().enumerate() {
                    if input != state.inputs[i] {
                        // A collision toggle need not change any integer plane.
                        changed_entities.push(state.entities[i]);
                        redone |= input.brush.collides != state.inputs[i].brush.collides;
                        state.own[i] = to_brush(&input, state.group.planes_mut());
                        state.inputs[i] = input;
                        touched[i] = true;
                    }
                }
                if touched.contains(&true) {
                    let (brushes, made) = operands(
                        &state.own,
                        &state.hosts,
                        Some((&touched, &state.made)),
                        state.group.planes(),
                    );
                    state.made = made;
                    for (i, b) in brushes.into_iter().enumerate() {
                        if state.group.brushes()[i] != b {
                            state.group.set(i, b);
                            redone = true;
                        }
                    }
                }
            }
            if redone {
                self.epochs += 1;
                state.epoch = self.epochs;
            }
            for i in state.group.take_changed() {
                changed_entities.push(state.entities[i as usize]);
            }
            // Baked or live again: its brushes hidden or shown, their meshes kept.
            let baked = world
                .get::<BrushGroup>(key)
                .is_some_and(BrushGroup::is_baked);
            if state.baked != baked {
                state.baked = baked;
                for &e in &state.entities {
                    if world.get::<FromBrush>(e).is_some()
                        && let Some(r) = world.get_mut::<MeshRenderer>(e)
                    {
                        r.visible = u32::from(!baked);
                    }
                }
            }
            seen.push(key);
        }
        // Groups whose brushes all went.
        let gone: Vec<Entity> = self
            .groups
            .keys()
            .copied()
            .filter(|k| !seen.contains(k))
            .collect();
        for k in gone {
            if let Some(state) = self.groups.remove(&k) {
                for e in &state.entities {
                    if self.places.get(e).is_some_and(|p| p.0 == k) {
                        self.places.remove(e);
                    }
                }
                changed_entities.extend(state.entities);
            }
        }
        changed_entities.sort_unstable_by_key(|e| e.to_bits());
        changed_entities.dedup();
        for e in changed_entities {
            self.remesh(world, e, geometry, materials);
        }
    }

    /// Makes brush `e`'s mesh again (or drops it, when it shows nothing or is gone); the
    /// old one is drawn until the scene's next extraction.
    fn remesh(
        &mut self,
        world: &mut World,
        e: Entity,
        geometry: &mut GeometryPool,
        materials: &mut MaterialTable,
    ) {
        if let Some(old) = self.meshes.remove(&e) {
            self.retired.push(old);
        }
        let place = self
            .places
            .get(&e)
            .and_then(|&(key, i)| self.groups.get(&key).map(|s| (s, i)));
        let Some((state, index)) = place else {
            if world.remove::<FromBrush>(e).is_some() {
                world.remove::<MeshRenderer>(e);
            }
            return;
        };
        let t = state.mesh(index, &mut self.polygons, &mut self.triangles);
        let input = &state.inputs[index];
        let tint = input.brush.tint;
        let visible = u32::from(!state.baked);
        if t.indices.is_empty() {
            if world.remove::<FromBrush>(e).is_some() {
                world.remove::<MeshRenderer>(e);
            }
            return;
        }
        // From the group's grid to the brush's own space, in metres.
        let linear = Mat3::from_cols_array(&input.linear).as_dmat3();
        let offset = Vec3::from_array(input.offset).as_dvec3();
        let inverse = linear.inverse();

        let positions: Vec<[f32; 3]> = t
            .positions
            .iter()
            .map(|p| (inverse * (*p - offset) * UNIT).as_vec3().to_array())
            .collect();
        let normals: Vec<[f32; 3]> = t
            .normals
            .iter()
            .map(|n| {
                (linear.transpose() * *n)
                    .normalize_or_zero()
                    .as_vec3()
                    .to_array()
            })
            .collect();
        let uvs: Vec<[f32; 2]> = t
            .uvs
            .iter()
            .map(|uv| [uv[0] as f32, uv[1] as f32])
            .collect();
        let mut indices = t.indices.clone();
        if linear.determinant() < 0.0 {
            // Mirrored: the triangles turn the other way in the brush's space.
            for tri in indices.chunks_mut(3) {
                tri.swap(1, 2);
            }
        }
        let data = MeshData {
            positions: &positions,
            normals: &normals,
            tangents: &[],
            uvs: &uvs,
            indices: &indices,
            meshlets: &[],
        };
        let mesh = match geometry.add_mesh(&data) {
            Ok(m) => m,
            Err(err) => {
                log::warn!(target: "engine_app::blockout", "a brush's mesh: {err:?}");
                return;
            }
        };
        let key = tint.map(f32::to_bits);
        self.meshes.insert(e, (mesh, key));
        let material = self.materials.acquire(materials, key, self.grid);
        world.insert(
            e,
            MeshRenderer {
                mesh,
                material,
                visible,
            },
        );
        if world.get::<FromBrush>(e).is_none() {
            world.insert(e, FromBrush);
            if world.get::<GlobalTransform>(e).is_none() {
                world.insert(e, GlobalTransform::IDENTITY);
            }
        }
    }
}

/// A brush's material: its tint over the grid.
fn material(tint: [u32; 4], grid: Option<TextureId>) -> MaterialDesc {
    MaterialDesc {
        base_color: tint.map(f32::from_bits),
        base_color_texture: grid.map(TextureRef::new),
        roughness: 0.85,
        metallic: 0.0,
        ..MaterialDesc::default()
    }
}

/// The grid: a metre's cell, 256 texels wide, dark lines on its edges and lighter ones
/// every 25 cm, with its smaller levels. The model preview's floor is drawn with it too.
pub(crate) fn grid_texture() -> TextureLevels {
    const SIZE: usize = 256;
    let srgb = |linear: f32| (linear.powf(1.0 / 2.2) * 255.0).round() as u8;
    let mut level: Vec<f32> = vec![0.0; SIZE * SIZE];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let line = |v: usize, every: usize, width: usize| {
                let m = v % every;
                m < width / 2 + width % 2 || m >= every - width / 2
            };
            let shade = if line(x, SIZE, 4) || line(y, SIZE, 4) {
                0.18
            } else if line(x, SIZE / 4, 2) || line(y, SIZE / 4, 2) {
                0.42
            } else {
                0.62
            };
            level[y * SIZE + x] = shade;
        }
    }
    let mut levels = Vec::new();
    let mut size = SIZE;
    loop {
        levels.push(
            level
                .iter()
                .flat_map(|&v| {
                    let c = srgb(v);
                    [c, c, c, 255]
                })
                .collect::<Vec<u8>>(),
        );
        if size == 1 {
            break;
        }
        let half = size / 2;
        let mut next = vec![0.0; half * half];
        for y in 0..half {
            for x in 0..half {
                let at = |dx: usize, dy: usize| level[(2 * y + dy) * size + 2 * x + dx];
                next[y * half + x] = (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) / 4.0;
            }
        }
        level = next;
        size = half;
    }
    TextureLevels {
        width: SIZE as u32,
        height: SIZE as u32,
        format: TextureFormat::Rgba8Srgb,
        levels,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    #[test]
    fn tint_churn_releases_materials_after_the_last_mesh() {
        let mut table = MaterialTable::new(3);
        let baseline = table.len();
        let mut cache = BrushMaterials::default();
        let tint = [1.0f32.to_bits(); 4];
        let first = cache.acquire(&mut table, tint, None);
        assert_eq!(first, cache.acquire(&mut table, tint, None));
        cache.release(&mut table, tint);
        let mut last = tint;
        for i in 1..=4096 {
            let next = [(i as f32 / 8192.0).to_bits(); 4];
            let current = cache.acquire(&mut table, next, None);
            assert_eq!(table.len(), baseline + 2);
            cache.release(&mut table, last);
            assert!(table.get(first).is_none());
            assert!(table.get(current).is_some());
            assert_eq!(table.len(), baseline + 1);
            last = next;
        }
        cache.release(&mut table, last);
        assert_eq!(table.len(), baseline);
        assert!(cache.0.is_empty());
    }

    #[test]
    fn a_hollow_brush_is_walls_around_its_size_and_a_cut_never_is() {
        let size = Vec3::new(4.0, 3.0, 4.0);
        let room = Brush::new(BrushShape::Box, size).with_hollow(0.2);
        assert!(room.is_room());
        assert_eq!(room.inside(), Brush::new(BrushShape::Box, size).parts());
        assert_eq!(
            room.parts(),
            engine_brush::shape::grown(&room.inside(), 200).unwrap()
        );
        let cut = room.clone().with_op(BrushOp::Cut);
        assert!(!cut.is_room() && cut.inside().is_empty());
        assert_eq!(cut.parts(), room.inside(), "a cut keeps its size");
        // In its group's grid, moved 3 m: a room there too.
        let mut planes = engine_brush::Planes::new();
        let input = Input {
            brush: room,
            linear: Mat3::IDENTITY.to_cols_array(),
            offset: [3000.0, 0.0, 0.0],
        };
        let b = to_brush(&input, &mut planes);
        assert!(b.is_room());
        assert_eq!((b.parts.len(), b.inside.len()), (1, 1));
    }

    /// The volume the group's surface encloses, in cubic grid units.
    fn volume(g: &Group) -> i64 {
        let mut v = 0.0;
        g.for_each_polygon(|_, p| {
            let c: Vec<engine_core::math::DVec3> = p.corners.iter().map(|c| c.to_f64()).collect();
            for i in 1..c.len() - 1 {
                v += c[0].dot(c[i].cross(c[i + 1])) / 6.0;
            }
        });
        v.round() as i64
    }

    #[test]
    fn collider_edges_list_each_edge_once() {
        let mut world = World::new();
        let group = world.spawn((Transform::IDENTITY, BrushGroup::default()));
        let b = world.spawn((
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            Brush::new(BrushShape::Box, Vec3::new(2.0, 1.0, 3.0)),
        ));
        world.set_parent(b, Some(group)).unwrap();
        let mut entities = Vec::new();
        engine_blockout::collect(&world, group, &mut entities, engine_runtime::is_inactive);
        let inputs: Vec<Input> = entities.iter().map(|&e| input(&world, group, e)).collect();
        let hosts = hosts_of(&world, &entities);
        let mut g = Group::new();
        let own: Vec<engine_brush::Brush> =
            inputs.iter().map(|i| to_brush(i, g.planes_mut())).collect();
        let (brushes, made) = operands(&own, &hosts, None, g.planes());
        g.rebuild(brushes);
        let mut blockout = Blockout::default();
        blockout.groups.insert(
            group,
            GroupState {
                group: g,
                cooked: None,
                entities,
                inputs,
                hosts,
                own,
                made,
                epoch: 0,
                baked: false,
            },
        );
        let mut edges = Vec::new();
        blockout.collider_edges(&world, &mut edges);
        // A box's twelve, not each twice (once per face beside it).
        assert_eq!(edges.len(), 12, "{edges:?}");
        // Compare all consumers of the live group with a packed record. Drop
        // the live group first so a reader that forgets the record fails.
        let snapshot = |blockout: &Blockout| {
            let (mut hulls, mut meshes, mut lines, mut v, mut t) = Default::default();
            blockout.hulls(group, &mut hulls);
            blockout.baked(group, &mut meshes);
            blockout.collider_edges(&world, &mut lines);
            blockout.surface_triangles(&world, &mut v, &mut t);
            (hulls, meshes, lines, v, t)
        };
        let live = snapshot(&blockout);
        let state = blockout.groups.get_mut(&group).unwrap();
        let id = engine_blockout::group_key(&state.inputs, &state.hosts);
        let data = Cooked::evaluate(&state.inputs, &state.hosts).encode(id);
        state.cooked = Cooked::decode(&data, id, state.inputs.len());
        state.group = Group::new();
        assert_eq!(snapshot(&blockout), live);
        let length: f32 = edges.iter().map(|[a, b]| a.distance(*b)).sum();
        assert!((length - 4.0 * (2.0 + 1.0 + 3.0)).abs() < 1e-4, "{length}");
    }

    #[test]
    fn a_window_below_a_wall_cuts_that_wall_and_not_the_floor() {
        let mut world = World::new();
        let group = world.spawn((Transform::IDENTITY, BrushGroup::default()));
        let brush = |world: &mut World, parent: Entity, at: Vec3, b: Brush| {
            let e = world.spawn((Transform::from_translation(at), b));
            world.set_parent(e, Some(parent)).unwrap();
            e
        };
        let box_of = |x: f32, y: f32, z: f32| Brush::new(BrushShape::Box, Vec3::new(x, y, z));
        // Boxes stand on their base, centred across. A floor 10 × 1 × 10 m; a wall
        // 2 × 4 × 1 m on it; a window 1 × 2 × 1.2 m below the wall, from 0.5 m down in the
        // floor to 1.5 m up the wall.
        let _floor = brush(
            &mut world,
            group,
            Vec3::new(0.0, -1.0, 0.0),
            box_of(10.0, 1.0, 10.0),
        );
        let wall = brush(&mut world, group, Vec3::ZERO, box_of(2.0, 4.0, 1.0));
        let window = brush(
            &mut world,
            wall,
            Vec3::new(0.0, -0.5, 0.0),
            box_of(1.0, 2.0, 1.2).with_op(BrushOp::Cut),
        );
        let evaluate = |world: &World| {
            let mut entities = Vec::new();
            engine_blockout::collect(world, group, &mut entities, engine_runtime::is_inactive);
            let inputs: Vec<Input> = entities.iter().map(|&e| input(world, group, e)).collect();
            let hosts = hosts_of(world, &entities);
            let mut g = Group::new();
            let own: Vec<engine_brush::Brush> =
                inputs.iter().map(|i| to_brush(i, g.planes_mut())).collect();
            let (brushes, made) = operands(&own, &hosts, None, g.planes());
            g.rebuild(brushes);
            (g, hosts, own, made)
        };
        let m3 = |v: f64| (v * 1e9).round() as i64;
        let (g, hosts, own, made) = evaluate(&world);
        assert_eq!(hosts, [None, None, Some(1)]);
        // The floor whole; the wall less the window's 1 × 1.5 × 1 m inside it.
        assert_eq!(volume(&g), m3(100.0 + 8.0 - 1.5));
        // Unchanged brushes reuse what their hosts were made of.
        let touched = [true, false, false];
        let (again, _) = operands(&own, &hosts, Some((&touched, &made)), g.planes());
        assert_eq!(again[1].made, made[1]);
        // The window a sibling of the wall, where it is in the world: it cuts the floor too
        // (1 × 0.5 × 1.2 m more).
        world.set_parent(window, Some(group)).unwrap();
        world.get_mut::<Transform>(window).unwrap().translation = Vec3::new(0.0, -0.5, 0.0);
        let (g, hosts, _, _) = evaluate(&world);
        assert_eq!(hosts, [None, None, None]);
        assert_eq!(volume(&g), m3(100.0 + 8.0 - 1.5 - 0.6));
    }
}
