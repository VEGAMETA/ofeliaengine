//! 2D lights and shadow occluders in scenes (ADR 0125 E13-6 Stage 2): [`Light2d`],
//! [`Occluder2d`], and the per-frame extractor that feeds [`engine_render2d::Lighting2d`].
//!
//! - **Components are independent of `engine_render2d`:** [`Light2d`] is plain data
//!   (`#[repr(C)]`, `Pod`), so games can replicate it through `NetSchema::replicate`,
//!   save it in scenes and save games, and edit or animate its fields from scripts and
//!   `.anim` clips.
//! - **Active zero-intensity lights stay lit:** a scene with no active [`Light2d`] runs on
//!   the unlit 2D path with zero extra passes; a scene with an active [`Light2d`] whose
//!   `intensity` is animated to `0.0` remains lit (dark) instead of snapping to unlit.
//! - **Interpolation:** light positions/directions and occluder transforms interpolate
//!   between ticks with the same `alpha` as [`crate::Sprite`].
//! - **Transforms:** `Spot` and `Directional` lights shine along their entity's local `+X`
//!   axis (angle 0 = right, positive rotation = counter-clockwise in XY). Light radius,
//!   height and cone angles are never scaled by `Transform.scale`. [`Occluder2d`] geometry
//!   applies the full world transform including scale and mirroring.

use core::f32::consts::PI;
use engine_core::math::{Affine3A, Mat2, Vec2, Vec3};
use engine_ecs::{
    Changed, Entity, GlobalTransform, QueryState, Transform, With, Without, World, bytemuck,
    reflect_component,
};
use engine_reflect::Reflect;
use engine_render2d::{LightPath2d, LightShape2d, Lighting2d, Shadow2d};
use engine_runtime::{Camera, Inactive};

/// Typed kind of a [`Light2d`] component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LightKind2d {
    /// Omnidirectional disk light with smooth falloff.
    #[default]
    Point,
    /// Cone light shining along the entity's local `+X` axis.
    Spot,
    /// Parallel light rays shining along the entity's local `+X` axis.
    Directional,
    /// Uniform linear ambient contribution summed across active ambient lights.
    Ambient,
}

impl LightKind2d {
    /// Numeric representation stored in [`Light2d::kind`].
    pub const fn to_u32(self) -> u32 {
        match self {
            Self::Point => Light2d::POINT,
            Self::Spot => Light2d::SPOT,
            Self::Directional => Light2d::DIRECTIONAL,
            Self::Ambient => Light2d::AMBIENT,
        }
    }

    /// Decodes a [`Light2d::kind`] value (unknown values fall back to [`Self::Point`]).
    pub const fn from_u32(value: u32) -> Self {
        match value {
            Light2d::SPOT => Self::Spot,
            Light2d::DIRECTIONAL => Self::Directional,
            Light2d::AMBIENT => Self::Ambient,
            _ => Self::Point,
        }
    }
}

/// Typed shadow mode of a [`Light2d`] component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShadowMode2d {
    /// Ignore occluders.
    #[default]
    Off,
    /// Single-sample hard shadow edge.
    Hard,
    /// Five-tap filtered shadow edge.
    Filtered,
}

impl ShadowMode2d {
    /// Numeric representation stored in [`Light2d::shadow`].
    pub const fn to_u32(self) -> u32 {
        match self {
            Self::Off => Light2d::SHADOW_OFF,
            Self::Hard => Light2d::SHADOW_HARD,
            Self::Filtered => Light2d::SHADOW_FILTERED,
        }
    }

    /// Decodes a [`Light2d::shadow`] value (unknown values fall back to [`Self::Off`]).
    pub const fn from_u32(value: u32) -> Self {
        match value {
            Light2d::SHADOW_HARD => Self::Hard,
            Light2d::SHADOW_FILTERED => Self::Filtered,
            _ => Self::Off,
        }
    }

    const fn to_render(self) -> Shadow2d {
        match self {
            Self::Off => Shadow2d::Off,
            Self::Hard => Shadow2d::Hard,
            Self::Filtered => Shadow2d::Filtered,
        }
    }
}

/// A 2D light source in a scene (ADR 0125 E13-6).
///
/// Plain data (`Pod`), so games replicate it directly (`NetSchema::replicate`), save it in
/// scenes and save games, animate `intensity` or `color` in `.anim` clips, and edit fields
/// from Luau scripts without allocations.
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable, Reflect)]
#[repr(C)]
pub struct Light2d {
    /// Light kind: [`Self::POINT`] (0), [`Self::SPOT`] (1), [`Self::DIRECTIONAL`] (2), or
    /// [`Self::AMBIENT`] (3).
    pub kind: u32,
    /// Linear RGB tint (multiplied by [`Self::intensity`] during extraction).
    #[reflect(hint = "color")]
    pub color: Vec3,
    /// Radiance multiplier (HDR allowed; 0 keeps the view lit/dark rather than unlit).
    #[reflect(min = 0.0, max = 1000.0)]
    pub intensity: f32,
    /// Reach in world metres for `Point` and `Spot` lights (not scaled by `Transform.scale`).
    #[reflect(min = 0.0, max = 10000.0)]
    pub radius: f32,
    /// Height above the sprite plane in metres (or vertical slope for `Directional`).
    #[reflect(min = 0.001, max = 1000.0)]
    pub height: f32,
    /// `Spot` inner half-angle of full brightness, in radians.
    #[reflect(hint = "degrees", min = 0.0, max = core::f64::consts::PI)]
    pub inner: f32,
    /// `Spot` outer cutoff half-angle, in radians (at least `inner`, at most π).
    #[reflect(hint = "degrees", min = 0.0, max = core::f64::consts::PI)]
    pub outer: f32,
    /// Shadow mode: [`Self::SHADOW_OFF`] (0), [`Self::SHADOW_HARD`] (1), or
    /// [`Self::SHADOW_FILTERED`] (2).
    pub shadow: u32,
}
reflect_component!(pod Light2d);

const _: () = assert!(core::mem::size_of::<Light2d>() == 40);

impl Default for Light2d {
    fn default() -> Self {
        Self::point(Vec3::ONE, 1.0, 4.0)
    }
}

impl Light2d {
    /// [`Self::kind`]: point light.
    pub const POINT: u32 = 0;
    /// [`Self::kind`]: spot light (shines along local `+X`).
    pub const SPOT: u32 = 1;
    /// [`Self::kind`]: directional light (shines along local `+X`).
    pub const DIRECTIONAL: u32 = 2;
    /// [`Self::kind`]: uniform ambient light (summed across active ambient entities).
    pub const AMBIENT: u32 = 3;

    /// [`Self::shadow`]: no shadows.
    pub const SHADOW_OFF: u32 = 0;
    /// [`Self::shadow`]: hard single-sample shadow strips.
    pub const SHADOW_HARD: u32 = 1;
    /// [`Self::shadow`]: five-tap filtered shadow strips.
    pub const SHADOW_FILTERED: u32 = 2;

    /// A point light with linear `color`, `intensity` and `radius` in metres.
    pub const fn point(color: Vec3, intensity: f32, radius: f32) -> Self {
        Self {
            kind: Self::POINT,
            color,
            intensity,
            radius,
            height: 1.5,
            inner: 0.4,
            outer: 0.7,
            shadow: Self::SHADOW_OFF,
        }
    }

    /// A spot light shining along local `+X` with half-angles `inner` and `outer` (radians).
    pub const fn spot(color: Vec3, intensity: f32, radius: f32, inner: f32, outer: f32) -> Self {
        Self {
            kind: Self::SPOT,
            color,
            intensity,
            radius,
            height: 1.5,
            inner,
            outer,
            shadow: Self::SHADOW_OFF,
        }
    }

    /// A directional light shining along local `+X`.
    pub const fn directional(color: Vec3, intensity: f32) -> Self {
        Self {
            kind: Self::DIRECTIONAL,
            color,
            intensity,
            radius: 4.0,
            height: 1.0,
            inner: 0.4,
            outer: 0.7,
            shadow: Self::SHADOW_OFF,
        }
    }

    /// An ambient light contributing `color * intensity` across the 2D view.
    pub const fn ambient(color: Vec3, intensity: f32) -> Self {
        Self {
            kind: Self::AMBIENT,
            color,
            intensity,
            radius: 4.0,
            height: 1.0,
            inner: 0.4,
            outer: 0.7,
            shadow: Self::SHADOW_OFF,
        }
    }

    /// Decoded light kind.
    pub const fn kind(&self) -> LightKind2d {
        LightKind2d::from_u32(self.kind)
    }

    /// Sets [`Self::kind`].
    pub fn set_kind(&mut self, kind: LightKind2d) {
        self.kind = kind.to_u32();
    }

    /// This light with [`Self::kind`] set.
    pub const fn with_kind(mut self, kind: LightKind2d) -> Self {
        self.kind = kind.to_u32();
        self
    }

    /// Decoded shadow mode.
    pub const fn shadow(&self) -> ShadowMode2d {
        ShadowMode2d::from_u32(self.shadow)
    }

    /// Sets [`Self::shadow`].
    pub fn set_shadow(&mut self, shadow: ShadowMode2d) {
        self.shadow = shadow.to_u32();
    }

    /// This light with [`Self::shadow`] set.
    pub const fn with_shadow(mut self, shadow: ShadowMode2d) -> Self {
        self.shadow = shadow.to_u32();
        self
    }

    /// This light with [`Self::height`] set.
    pub const fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }
}

/// Geometric shape of an [`Occluder2d`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum OccluderShape2d {
    /// Axis-aligned box in local space (always closed, four edges).
    #[default]
    Box,
    /// Arbitrary polygon (closed loop) or open polyline chain (concave allowed).
    Polygon,
}

/// Shadow-casting 2D geometry independent of physics colliders (ADR 0125 E13-6).
///
/// Full world transform (including scale and reflection) is applied to the occluder's
/// local geometry.
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct Occluder2d {
    /// Box (always closed) or polygon/chain.
    pub shape: OccluderShape2d,
    /// Half-width and half-height in local metres for [`OccluderShape2d::Box`].
    pub half_extents: Vec2,
    /// Local-space offset applied to both boxes and polygons.
    pub offset: Vec2,
    /// Local-space vertices for [`OccluderShape2d::Polygon`].
    pub points: Vec<Vec2>,
    /// For [`OccluderShape2d::Polygon`]: true closes the loop back to vertex 0; false leaves
    /// an open chain of segments. Ignored for [`OccluderShape2d::Box`] (always closed).
    pub closed: bool,
}
reflect_component!(Occluder2d);

impl Default for Occluder2d {
    fn default() -> Self {
        Self::box_shape(Vec2::splat(0.5))
    }
}

impl Occluder2d {
    /// Soft editor cap on authored polygon vertices.
    pub const MAX_POINTS: usize = 64;

    /// A closed box occluder with local `half_extents`.
    pub fn box_shape(half_extents: Vec2) -> Self {
        Self {
            shape: OccluderShape2d::Box,
            half_extents,
            offset: Vec2::ZERO,
            points: Vec::new(),
            closed: true,
        }
    }

    /// A closed polygon occluder (concave contours supported).
    pub fn polygon(points: Vec<Vec2>) -> Self {
        Self {
            shape: OccluderShape2d::Polygon,
            half_extents: Vec2::splat(0.5),
            offset: Vec2::ZERO,
            points,
            closed: true,
        }
    }

    /// An open chain of shadow-casting segments.
    pub fn chain(points: Vec<Vec2>) -> Self {
        Self {
            shape: OccluderShape2d::Polygon,
            half_extents: Vec2::splat(0.5),
            offset: Vec2::ZERO,
            points,
            closed: false,
        }
    }

    /// Appends this occluder's world-space shadow edges transformed by 2D affine `pose`
    /// (`[m00, m01, m10, m11, tx, ty]`) to `out`.
    pub(crate) fn push_edges_pose(&self, pose: &Pose2d, out: &mut Vec<[Vec2; 2]>) {
        let map = |local: Vec2| -> Vec2 {
            let p = local + self.offset;
            Vec2::new(
                pose[0] * p.x + pose[2] * p.y + pose[4],
                pose[1] * p.x + pose[3] * p.y + pose[5],
            )
        };
        match self.shape {
            OccluderShape2d::Box => {
                let h = self.half_extents.abs();
                if !h.is_finite() || h.x <= 0.0 || h.y <= 0.0 {
                    return;
                }
                let corners = [
                    map(Vec2::new(-h.x, -h.y)),
                    map(Vec2::new(h.x, -h.y)),
                    map(Vec2::new(h.x, h.y)),
                    map(Vec2::new(-h.x, h.y)),
                ];
                for i in 0..4 {
                    let a = corners[i];
                    let b = corners[(i + 1) % 4];
                    if a.is_finite() && b.is_finite() && a != b {
                        out.push([a, b]);
                    }
                }
            }
            OccluderShape2d::Polygon => {
                let n = self.points.len();
                if n < 2 {
                    return;
                }
                let count = if self.closed && n >= 3 { n } else { n - 1 };
                for i in 0..count {
                    let a = map(self.points[i]);
                    let b = map(self.points[(i + 1) % n]);
                    if a.is_finite() && b.is_finite() && a != b {
                        out.push([a, b]);
                    }
                }
            }
        }
    }

    /// Appends this occluder's world-space edges transformed by `world` to `out`.
    pub fn push_edges(&self, world: &Affine3A, out: &mut Vec<[Vec2; 2]>) {
        self.push_edges_pose(&pose_of(world), out);
    }

    /// Appends this occluder's world-space edges for `entity` in `world` to `out` (using
    /// `GlobalTransform`, falling back to `Transform`). Used by editor viewport overlays.
    pub fn world_edges(&self, world: &World, entity: Entity, out: &mut Vec<[Vec2; 2]>) {
        let affine = world
            .get::<GlobalTransform>(entity)
            .map(|g| g.0)
            .or_else(|| world.get::<Transform>(entity).map(Transform::to_affine))
            .unwrap_or(Affine3A::IDENTITY);
        self.push_edges(&affine, out);
    }
}

/// Full 2D affine `[x.x, x.y, y.x, y.y, t.x, t.y]`: preserves scale, shear and reflection.
type Pose2d = [f32; 6];

fn pose_of(global: &Affine3A) -> Pose2d {
    let x = global.matrix3.x_axis;
    let y = global.matrix3.y_axis;
    let t = global.translation;
    [x.x, x.y, y.x, y.y, t.x, t.y]
}

fn lerp_pose(a: &Pose2d, b: &Pose2d, t: f32) -> Pose2d {
    core::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// World-space XY position and unit direction of local `+X` for a 2D light.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LightPose {
    position: Vec2,
    direction: Vec2,
}

impl Default for LightPose {
    fn default() -> Self {
        Self {
            position: Vec2::ZERO,
            direction: Vec2::X,
        }
    }
}

fn light_pose_of(global: &Affine3A) -> LightPose {
    let dir = Vec2::new(global.matrix3.x_axis.x, global.matrix3.x_axis.y)
        .try_normalize()
        .unwrap_or(Vec2::X);
    LightPose {
        position: Vec2::new(global.translation.x, global.translation.y),
        direction: dir,
    }
}

fn lerp_light_pose(a: LightPose, b: LightPose, t: f32) -> LightPose {
    let position = a.position.lerp(b.position, t);
    let angle = a
        .direction
        .perp_dot(b.direction)
        .atan2(a.direction.dot(b.direction));
    let direction = (Mat2::from_angle(angle * t) * a.direction)
        .try_normalize()
        .unwrap_or(b.direction);
    LightPose {
        position,
        direction,
    }
}

#[derive(Clone, Copy, Default)]
struct LightEntry {
    entity: Entity,
    before: LightPose,
    current: LightPose,
    moved: u64,
}

#[derive(Clone, Copy, Default)]
struct OccluderEntry {
    entity: Entity,
    before: Pose2d,
    current: Pose2d,
    moved: u64,
}

type MovedLights =
    QueryState<(Entity, &'static GlobalTransform), (With<Light2d>, Changed<GlobalTransform>)>;
type MovedOccluders =
    QueryState<(Entity, &'static GlobalTransform), (With<Occluder2d>, Changed<GlobalTransform>)>;
type ActiveLights =
    QueryState<(Entity, &'static Light2d, &'static GlobalTransform), Without<Inactive>>;
type ActiveOccluders =
    QueryState<(Entity, &'static Occluder2d, &'static GlobalTransform), Without<Inactive>>;

/// Extracts active [`Light2d`] and [`Occluder2d`] entities into a reusable [`Lighting2d`]
/// with tick-to-tick interpolation and zero per-frame allocations in steady state.
pub(crate) struct Lights2d {
    lighting: Lighting2d,
    tick: u64,
    light_entries: Vec<LightEntry>,
    occluder_entries: Vec<OccluderEntry>,
    moved_lights: MovedLights,
    moved_occluders: MovedOccluders,
    active_lights: ActiveLights,
    active_occluders: ActiveOccluders,
}

impl Lights2d {
    pub(crate) fn new(world: &mut World) -> Self {
        Self {
            lighting: Lighting2d::default(),
            tick: 0,
            light_entries: Vec::new(),
            occluder_entries: Vec::new(),
            moved_lights: QueryState::new(world),
            moved_occluders: QueryState::new(world),
            active_lights: QueryState::new(world),
            active_occluders: QueryState::new(world),
        }
    }

    fn light_entry(entries: &mut Vec<LightEntry>, e: Entity) -> &mut LightEntry {
        let index = e.index() as usize;
        if index >= entries.len() {
            entries.resize(index + 1, LightEntry::default());
        }
        &mut entries[index]
    }

    fn occluder_entry(entries: &mut Vec<OccluderEntry>, e: Entity) -> &mut OccluderEntry {
        let index = e.index() as usize;
        if index >= entries.len() {
            entries.resize(index + 1, OccluderEntry::default());
        }
        &mut entries[index]
    }

    /// Records world transforms of moved 2D lights and occluders after a fixed tick.
    pub(crate) fn end_tick(&mut self, world: &World) {
        self.tick += 1;
        let tick = self.tick;
        let light_entries = &mut self.light_entries;
        self.moved_lights
            .for_each_chunk_readonly(world, |(entities, globals)| {
                for (&e, global) in entities.iter().zip(globals) {
                    let now = light_pose_of(&global.0);
                    let entry = Self::light_entry(light_entries, e);
                    entry.before = if entry.entity == e {
                        entry.current
                    } else {
                        now
                    };
                    entry.entity = e;
                    entry.current = now;
                    entry.moved = tick;
                }
            });
        let occluder_entries = &mut self.occluder_entries;
        self.moved_occluders
            .for_each_chunk_readonly(world, |(entities, globals)| {
                for (&e, global) in entities.iter().zip(globals) {
                    let now = pose_of(&global.0);
                    let entry = Self::occluder_entry(occluder_entries, e);
                    entry.before = if entry.entity == e {
                        entry.current
                    } else {
                        now
                    };
                    entry.entity = e;
                    entry.current = now;
                    entry.moved = tick;
                }
            });
    }

    /// Returns whether the world currently has any active [`Light2d`] entity.
    pub(crate) fn has_active(&mut self, world: &World) -> bool {
        self.active_lights.iter_readonly(world).next().is_some()
    }

    /// Populates the reusable [`Lighting2d`] for one 2D frame with interpolation factor
    /// `alpha` and camera path `light_path_2d` (`Camera::LIGHT_PATH_DIRECT` or
    /// `Camera::LIGHT_PATH_TEXTURE`).
    pub(crate) fn record(
        &mut self,
        world: &World,
        alpha: f32,
        light_path_2d: u32,
    ) -> &mut Lighting2d {
        engine_profiler::zone!("app::Lights2d::record");
        self.lighting.clear();
        self.lighting.path = if light_path_2d == Camera::LIGHT_PATH_TEXTURE {
            LightPath2d::Texture
        } else {
            LightPath2d::Direct
        };
        let tick = self.tick;
        let mut ambient_sum = Vec3::ZERO;
        let mut has_ambient = false;
        let mut any_shadow = false;
        let light_entries = &self.light_entries;
        let lighting = &mut self.lighting;
        self.active_lights
            .for_each_chunk_readonly(world, |(entities, lights, globals)| {
                for ((&e, light), global) in entities.iter().zip(lights).zip(globals) {
                    let color = if light.color.is_finite() && light.intensity.is_finite() {
                        light.color.max(Vec3::ZERO) * light.intensity.max(0.0)
                    } else {
                        Vec3::ZERO
                    };
                    if light.kind() == LightKind2d::Ambient {
                        has_ambient = true;
                        ambient_sum += color;
                        continue;
                    }
                    let pose = light_pose_at(light_entries, e, &global.0, tick, alpha);
                    let shadow = light.shadow().to_render();
                    if shadow != Shadow2d::Off && color.max_element() > 0.0 {
                        any_shadow = true;
                    }
                    let height = if light.height.is_finite() {
                        light.height.max(1e-3)
                    } else {
                        1.0
                    };
                    let shape = match light.kind() {
                        LightKind2d::Point => LightShape2d::Point {
                            center: pose.position,
                            radius: light.radius.max(0.0),
                        },
                        LightKind2d::Spot => {
                            let outer = if light.outer.is_finite() {
                                light.outer.clamp(0.0, PI)
                            } else {
                                0.0
                            };
                            let inner = if light.inner.is_finite() {
                                light.inner.clamp(0.0, outer)
                            } else {
                                0.0
                            };
                            LightShape2d::Spot {
                                center: pose.position,
                                radius: light.radius.max(0.0),
                                direction: pose.direction,
                                inner,
                                outer,
                            }
                        }
                        LightKind2d::Directional => LightShape2d::Directional {
                            direction: pose.direction,
                        },
                        LightKind2d::Ambient => unreachable!(),
                    };
                    lighting.lights.push(engine_render2d::Light2d {
                        shape,
                        color,
                        height,
                        shadow,
                    });
                }
            });
        if has_ambient {
            lighting.ambient = Some(ambient_sum);
        }
        if any_shadow {
            let occluder_entries = &self.occluder_entries;
            self.active_occluders.for_each_chunk_readonly(
                world,
                |(entities, occluders, globals)| {
                    for ((&e, occluder), global) in entities.iter().zip(occluders).zip(globals) {
                        let pose = occluder_pose_at(occluder_entries, e, &global.0, tick, alpha);
                        occluder.push_edges_pose(&pose, &mut lighting.edges);
                    }
                },
            );
        }
        &mut self.lighting
    }
}

fn light_pose_at(
    entries: &[LightEntry],
    e: Entity,
    global: &Affine3A,
    tick: u64,
    alpha: f32,
) -> LightPose {
    let now = light_pose_of(global);
    let Some(entry) = entries.get(e.index() as usize) else {
        return now;
    };
    if entry.entity == e && entry.moved == tick && entry.before != now {
        lerp_light_pose(entry.before, now, alpha)
    } else {
        now
    }
}

fn occluder_pose_at(
    entries: &[OccluderEntry],
    e: Entity,
    global: &Affine3A,
    tick: u64,
    alpha: f32,
) -> Pose2d {
    let now = pose_of(global);
    let Some(entry) = entries.get(e.index() as usize) else {
        return now;
    };
    if entry.entity == e && entry.moved == tick && entry.before != now {
        lerp_pose(&entry.before, &now, alpha)
    } else {
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_core::math::Quat;

    #[test]
    fn zero_intensity_active_light_stays_lit() {
        let mut world = World::new();
        let mut lights = Lights2d::new(&mut world);
        // Empty world -> unlit.
        assert!(
            !lights
                .record(&world, 1.0, Camera::LIGHT_PATH_DIRECT)
                .is_lit()
        );

        // Zero-intensity point light -> still lit (dark), never snaps back to unlit.
        let e = world.spawn((
            Transform::IDENTITY,
            GlobalTransform(Affine3A::IDENTITY),
            Light2d::point(Vec3::ONE, 0.0, 5.0),
        ));
        let recorded = lights.record(&world, 1.0, Camera::LIGHT_PATH_DIRECT);
        assert!(recorded.is_lit());
        assert_eq!(recorded.lights.len(), 1);
        assert_eq!(recorded.lights[0].color, Vec3::ZERO);

        // Zero-intensity ambient light -> still lit (ambient = Some(ZERO)).
        world.insert(e, Light2d::ambient(Vec3::ONE, 0.0));
        let recorded = lights.record(&world, 1.0, Camera::LIGHT_PATH_DIRECT);
        assert!(recorded.is_lit());
        assert_eq!(recorded.ambient, Some(Vec3::ZERO));
    }

    #[test]
    fn ambient_sums_in_linear_hdr_space() {
        let mut world = World::new();
        let mut lights = Lights2d::new(&mut world);
        world.spawn((
            GlobalTransform(Affine3A::IDENTITY),
            Light2d::ambient(Vec3::new(0.8, 0.2, 0.1), 2.0),
        ));
        world.spawn((
            GlobalTransform(Affine3A::IDENTITY),
            Light2d::ambient(Vec3::new(0.4, 0.5, 0.3), 1.0),
        ));
        let recorded = lights.record(&world, 1.0, Camera::LIGHT_PATH_TEXTURE);
        assert_eq!(recorded.path, LightPath2d::Texture);
        assert_eq!(recorded.ambient, Some(Vec3::new(2.0, 0.9, 0.5)));
    }

    #[test]
    fn spot_direction_uses_local_plus_x_and_ignores_scale_on_radius() {
        let mut world = World::new();
        let mut lights = Lights2d::new(&mut world);
        let t = Transform::from_xyz(2.0, 3.0, 0.0)
            .with_rotation(Quat::from_rotation_z(core::f32::consts::FRAC_PI_2))
            .with_scale(Vec3::new(5.0, 5.0, 1.0));
        world.spawn((
            t,
            GlobalTransform(t.to_affine()),
            Light2d::spot(Vec3::ONE, 2.0, 4.0, 0.3, 0.6).with_height(1.25),
        ));
        let recorded = lights.record(&world, 1.0, Camera::LIGHT_PATH_DIRECT);
        assert_eq!(recorded.lights.len(), 1);
        let l = recorded.lights[0];
        assert_eq!(l.height, 1.25);
        match l.shape {
            LightShape2d::Spot {
                center,
                radius,
                direction,
                inner,
                outer,
            } => {
                assert!(center.abs_diff_eq(Vec2::new(2.0, 3.0), 1e-5));
                assert_eq!(radius, 4.0);
                assert!(direction.abs_diff_eq(Vec2::Y, 1e-5), "got {direction}");
                assert_eq!(inner, 0.3);
                assert_eq!(outer, 0.6);
            }
            other => panic!("expected spot, got {other:?}"),
        }
    }

    #[test]
    fn occluder_applies_full_transform_scale_and_reflection() {
        let mut world = World::new();
        let mut lights = Lights2d::new(&mut world);
        world.spawn((
            GlobalTransform(Affine3A::IDENTITY),
            Light2d::point(Vec3::ONE, 1.0, 10.0).with_shadow(ShadowMode2d::Hard),
        ));
        let t = Transform::from_xyz(1.0, 2.0, 0.0).with_scale(Vec3::new(-2.0, 3.0, 1.0));
        world.spawn((
            t,
            GlobalTransform(t.to_affine()),
            Occluder2d::chain(vec![Vec2::new(0.0, 0.0), Vec2::new(1.0, 1.0)]),
        ));
        let recorded = lights.record(&world, 1.0, Camera::LIGHT_PATH_DIRECT);
        assert_eq!(recorded.edges.len(), 1);
        assert!(recorded.edges[0][0].abs_diff_eq(Vec2::new(1.0, 2.0), 1e-5));
        assert!(recorded.edges[0][1].abs_diff_eq(Vec2::new(-1.0, 5.0), 1e-5));
    }

    #[test]
    fn light_and_occluder_interpolate_between_ticks() {
        let mut world = World::new();
        let mut lights = Lights2d::new(&mut world);
        let e_light = world.spawn((
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 0.0, 0.0))),
            Light2d::spot(Vec3::ONE, 1.0, 5.0, 0.2, 0.5).with_shadow(ShadowMode2d::Hard),
        ));
        let e_occ = world.spawn((
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 0.0, 0.0))),
            Occluder2d::chain(vec![Vec2::ZERO, Vec2::X]),
        ));
        lights.end_tick(&world);
        // Move light +2 along X and rotate +90 deg CCW; move occluder +4 along Y.
        *world.get_mut::<GlobalTransform>(e_light).unwrap() =
            GlobalTransform(Affine3A::from_rotation_translation(
                Quat::from_rotation_z(core::f32::consts::FRAC_PI_2),
                Vec3::new(2.0, 0.0, 0.0),
            ));
        *world.get_mut::<GlobalTransform>(e_occ).unwrap() =
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 4.0, 0.0)));
        lights.end_tick(&world);

        let recorded = lights.record(&world, 0.5, Camera::LIGHT_PATH_DIRECT);
        match recorded.lights[0].shape {
            LightShape2d::Spot {
                center, direction, ..
            } => {
                assert!(center.abs_diff_eq(Vec2::new(1.0, 0.0), 1e-5));
                let expected = Vec2::splat(core::f32::consts::FRAC_1_SQRT_2);
                assert!(direction.abs_diff_eq(expected, 1e-5), "got {direction}");
            }
            other => panic!("expected spot, got {other:?}"),
        }
        assert!(recorded.edges[0][0].abs_diff_eq(Vec2::new(0.0, 2.0), 1e-5));
        assert!(recorded.edges[0][1].abs_diff_eq(Vec2::new(1.0, 2.0), 1e-5));
    }

    #[test]
    fn inactive_lights_are_ignored() {
        let mut world = World::new();
        let mut lights = Lights2d::new(&mut world);
        world.spawn((
            GlobalTransform(Affine3A::IDENTITY),
            Light2d::point(Vec3::ONE, 2.0, 5.0),
            Inactive,
        ));
        assert!(
            !lights
                .record(&world, 1.0, Camera::LIGHT_PATH_DIRECT)
                .is_lit()
        );
    }
}
