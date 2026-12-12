//! Luau queries in the scene's Box2D world (ADR 0125, E13-5).

use crate::{ScenePhysics2d, script_views};
use engine_core::math::Vec2;
use engine_ecs::Entity;
use engine_physics2d::{Hit2d, QueryFilter2d, Shape};
use engine_script::mlua::{self, AnyUserData, Function, Lua, Table, UserData, Value, Vector};
use std::cell::{Cell, RefCell};

pub(crate) const TYPE_NAMES: &[&str] = &["PhysicsFilter2d", "PhysicsShape2d"];

pub(crate) const DEFINITIONS: &str = r#"
declare extern type PhysicsFilter2d with
end

export type PhysicsShape2d =
    { shape: "Box", half_extents: vector }
    | { shape: "Circle", radius: number }
    | { shape: "Capsule", radius: number, half_length: number }

declare physics2d: {
    -- Hit data on the XY plane. The result vectors' Z is zero.
    raycast: (origin: vector, direction: vector, max_distance: number, filter: PhysicsFilter2d?) -> (Entity?, vector?, vector?, number?),
    cast: (shape: PhysicsShape2d, origin: vector, angle: number, direction: vector, max_distance: number, filter: PhysicsFilter2d?) -> (Entity?, vector?, vector?, number?),
    overlap: (shape: PhysicsShape2d, center: vector, angle: number, filter: PhysicsFilter2d?) -> () -> Entity?,
    -- A list of layers from 0 to 63. Nil selects all layers.
    filter: (layers: { number }?, ignore: Entity?) -> PhysicsFilter2d,
}
"#;

thread_local! {
    static OPEN_PHYSICS2D: Cell<*const ScenePhysics2d> = const { Cell::new(core::ptr::null()) };
}

struct RestoreScene(*const ScenePhysics2d);

impl Drop for RestoreScene {
    fn drop(&mut self) {
        OPEN_PHYSICS2D.set(self.0);
    }
}

/// Opens the world while a stage runs or resumes. The player gets its borrow back
/// when a breakpoint returns control, and opens it anew before resuming the stage.
pub(crate) fn with_scene<R>(physics: Option<&ScenePhysics2d>, run: impl FnOnce() -> R) -> R {
    let pointer = physics.map_or(core::ptr::null(), core::ptr::from_ref);
    let _restore = RestoreScene(OPEN_PHYSICS2D.replace(pointer));
    run()
}

fn query<R>(run: impl FnOnce(&ScenePhysics2d) -> mlua::Result<R>) -> mlua::Result<Option<R>> {
    // SAFETY: with_scene borrows the world through this callback. None of the query
    // callbacks runs another script or waits at a breakpoint.
    unsafe { OPEN_PHYSICS2D.get().as_ref() }
        .map(run)
        .transpose()
}

pub(crate) fn install(lua: &Lua) -> mlua::Result<()> {
    let physics = lua.create_table_with_capacity(0, 4)?;
    physics.set("filter", lua.create_function(make_filter)?)?;
    physics.set("raycast", lua.create_function(raycast)?)?;
    physics.set("overlap", lua.create_function(overlap)?)?;
    physics.set("cast", lua.create_function(cast)?)?;
    lua.globals().set("physics2d", physics)
}

struct PhysicsFilter2d {
    layers: u64,
    ignore: Option<Entity>,
}

impl UserData for PhysicsFilter2d {}

fn make_filter(_: &Lua, (layers, ignore): (Option<Table>, Value)) -> mlua::Result<PhysicsFilter2d> {
    let mut mask = u64::MAX;
    if let Some(layers) = layers {
        mask = 0;
        for layer in layers.sequence_values::<f64>() {
            let layer = layer?;
            if !(0.0..64.0).contains(&layer) || layer.fract() != 0.0 {
                return Err(mlua::Error::runtime(
                    "physics2d.filter: layers must be integers from 0 to 63",
                ));
            }
            mask |= 1_u64 << layer as u32;
        }
    }
    let ignore = if ignore.is_nil() {
        None
    } else {
        Some(script_views::value_entity(&ignore).ok_or_else(|| {
            mlua::Error::runtime("physics2d.filter: expected an entity to ignore")
        })?)
    };
    Ok(PhysicsFilter2d {
        layers: mask,
        ignore,
    })
}

fn filter(physics: &ScenePhysics2d, filter: Option<AnyUserData>) -> mlua::Result<QueryFilter2d> {
    let Some(filter) = filter else {
        return Ok(QueryFilter2d::default());
    };
    let filter = filter.borrow::<PhysicsFilter2d>()?;
    Ok(QueryFilter2d {
        layers: filter.layers,
        ignore: filter.ignore.and_then(|entity| physics.body_of(entity)),
    })
}

fn xy(vector: Vector) -> Vec2 {
    Vec2::new(vector.x(), vector.y())
}

fn vector(value: Vec2) -> Value {
    Value::Vector(Vector::new(value.x, value.y, 0.0))
}

fn shape(value: &Table) -> mlua::Result<Shape> {
    let name = value.raw_get::<mlua::LuaString>("shape")?;
    match name.as_bytes().as_ref() {
        b"Box" => Ok(Shape::Box {
            half_extents: xy(value.raw_get("half_extents")?),
        }),
        b"Circle" => Ok(Shape::Circle {
            radius: value.raw_get("radius")?,
        }),
        b"Capsule" => Ok(Shape::Capsule {
            radius: value.raw_get("radius")?,
            half_length: value.raw_get("half_length")?,
        }),
        _ => Err(mlua::Error::runtime(
            "physics2d: expected a Box, Circle or Capsule query shape",
        )),
    }
}

type HitValues = (Value, Value, Value, Value);
const MISS: HitValues = (Value::Nil, Value::Nil, Value::Nil, Value::Nil);

fn hit_values(physics: &ScenePhysics2d, hit: Hit2d, distance: f32) -> HitValues {
    (
        physics
            .entity_of(hit.body)
            .map_or(Value::Nil, script_views::entity_value),
        vector(hit.point),
        vector(hit.normal),
        Value::Number(f64::from(distance * hit.fraction)),
    )
}

fn translation(origin: Vec2, direction: Vector, distance: f32) -> Option<Vec2> {
    if !origin.is_finite() || !distance.is_finite() || distance <= 0.0 {
        return None;
    }
    let movement = xy(direction).try_normalize()? * distance;
    (origin + movement).is_finite().then_some(movement)
}

fn raycast(
    _: &Lua,
    (origin, direction, distance, layers): (Vector, Vector, f32, Option<AnyUserData>),
) -> mlua::Result<HitValues> {
    let origin = xy(origin);
    let Some(movement) = translation(origin, direction, distance) else {
        return Ok(MISS);
    };
    Ok(query(|physics| {
        let filter = filter(physics, layers)?;
        Ok(physics
            .backend()
            .raycast(origin, movement, filter)
            .map_or(MISS, |hit| hit_values(physics, hit, distance)))
    })?
    .unwrap_or(MISS))
}

type OverlapArgs = (Table, Vector, f32, Option<AnyUserData>);

fn overlap(lua: &Lua, (geometry, center, angle, layers): OverlapArgs) -> mlua::Result<Function> {
    let center = xy(center);
    let geometry = shape(&geometry)?;
    let entities: Vec<_> = query(|physics| {
        let filter = filter(physics, layers)?;
        let mut bodies = Vec::new();
        if center.is_finite() && angle.is_finite() {
            physics.backend().overlap_shape(
                geometry,
                center,
                angle % core::f32::consts::TAU,
                filter,
                &mut bodies,
            );
        }
        Ok(bodies
            .into_iter()
            .filter_map(|body| physics.entity_of(body))
            .collect())
    })?
    .unwrap_or_default();
    let next = RefCell::new(entities.into_iter());
    lua.create_function(move |_, ()| {
        Ok(next
            .borrow_mut()
            .next()
            .map_or(Value::Nil, script_views::entity_value))
    })
}

type CastArgs = (Table, Vector, f32, Vector, f32, Option<AnyUserData>);

fn cast(
    _: &Lua,
    (geometry, origin, angle, direction, distance, layers): CastArgs,
) -> mlua::Result<HitValues> {
    let origin = xy(origin);
    let geometry = shape(&geometry)?;
    let Some(movement) = translation(origin, direction, distance).filter(|_| angle.is_finite())
    else {
        return Ok(MISS);
    };
    Ok(query(|physics| {
        let filter = filter(physics, layers)?;
        Ok(physics
            .backend()
            .cast_shape(
                geometry,
                origin,
                angle % core::f32::consts::TAU,
                movement,
                filter,
            )
            .map_or(MISS, |hit| hit_values(physics, hit, distance)))
    })?
    .unwrap_or(MISS))
}
