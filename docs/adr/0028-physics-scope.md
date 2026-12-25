# 0028. Physics scope: Jolt stays, own 3D solver deferred; 2D on Box2D v3

- Status: Accepted (team decision, 2026-09-26)
- Date: 2026-09-26
- Amends: [ADR 0018](0018-physics-interface-and-jolt.md), CLAUDE.md §1, §2, §8, §17

> **Update 2026-10-01 ([ADR 0066](0066-physics-queries-characters-rollback.md)):** trigger 1
> measured. Jolt saves and restores 1 000 contacting bodies in 0.27 + 0.21 ms, 10 000 in
> 5.6–6.1 + 2.4–2.7 ms (one thread). Not acted on: rollback games rarely simulate
> thousands of bodies.

## Context

CLAUDE.md §8 planned our own Rust physics (P2) as a parallel track, measured against
Jolt, which is the reference and fallback. P0 (interface) and P1 (Jolt backend,
benchmark suite, determinism test) are done (ADR 0018).

What P1 showed:
- Jolt is fast. On ref-1 a 5,000-body pile steps in 3.99 ms on 16 threads.
- Jolt is deterministic across thread counts (test).
- Jolt already carries our non-standard gravity (fields, point attractors, per-body
  vectors) through a step listener.
- Matching its stability (stacks, joints, CCD, sleeping) is a multi-month effort. The
  acceptance bar is within 10% on the suite.

CLAUDE.md §1 left 2D physics open: our own solver or Box2D v3.

## Options

### 3D

1. **Continue P2 now.** Months of work before it can replace anything, and it competes
   with the editor, scripting and assets, without which the engine is not usable.
2. **Stay on Jolt; defer P2 with explicit reopen triggers** (chosen).

### 2D

1. **Own 2D solver** in the spirit of Box2D v3. Same cost argument as P2, smaller.
2. **Rust port** (for example Rapier 2D, Apache-2.0). A different design from Box2D v3,
   and a large dependency tree.
3. **Box2D v3 as vendored C source behind a C shim** (chosen):
   - about 40 C files, MIT, no dependencies;
   - builds with the `cc` crate in seconds;
   - the shim exposes integer ids and plain arguments, so Rust never mirrors Box2D's
     structs, which change between versions.

## Decision

- **3D: Jolt is the physics engine.** P2 (`engine_physics_native`) is deferred. It is
  reopened only on one of these triggers, each backed by a measurement:
  1. rollback netcode needs per-tick save/restore of many bodies, and Jolt's
     `SaveState`/`RestoreState` is too slow for the tick budget (to be measured when
     rollback is built);
  2. a gameplay feature Jolt cannot express through its API or a step listener;
  3. a Jolt maintenance problem (license change, abandoned upstream).
- **2D: `engine_physics2d` on Box2D v3.1.1** (vendored in `third_party/box2d`). 2D physics
  is not a priority, so the first cut is small:
  - static, kinematic and dynamic bodies; box and circle shapes;
  - stepping; transforms and velocities; begin-contact events;
  - single-threaded;
  - deterministic for the same binary (test).
  - Joints, polygons, chains, queries, sensors and Box2D's task system on our job
    system come when a game needs them.

## Consequences

- The physics roadmap is now "Jolt features we expose": character controller, queries,
  ragdolls, and debug visualization in the editor.
- The build needs a C/C++ compiler for Jolt and Box2D (already true for Jolt).
- `PhysicsBackend` stays a trait. A second 3D backend remains possible, and the
  benchmark suite and determinism tests stay as the acceptance gate if P2 is reopened.
- The 2D API is a concrete type (`World2d`), not a trait: there is no second 2D backend
  to abstract over.

## Addendum (2026-12-24) — 2D physics joints on Box2D v3.2.0 (E14.3 Stage 2)

Following Codex's approved E14.3 Stage 2 plan (separate `Joint2d` component for Box2D
with `Revolute`, `Distance`, `Weld`, and `Prismatic`), 2D joint support is wired from the
Box2D C shim through `ScenePhysics2d` and the editor:

- **Box2D shim & `engine_physics2d` (`csrc/shim.c`, `src/lib.rs`):**
  - Added `Joint2dId` (wrapping Box2D's generational `b2JointId` via `b2StoreJointId` /
    `b2LoadJointId`), `Spring2d`, `Joint2dKind::{Revolute, Distance, Weld, Prismatic}`,
    `Joint2dDesc`, `World2d::create_joint`, `World2d::destroy_joint`, and
    `World2d::is_joint_valid`.
  - World-anchored joints (`body_b: None`) attach to a lazily created internal shapeless
    static ground body at `(0, 0)`, adding zero Box2D bodies to worlds without world joints.
  - `Distance` sets `enableSpring = true` when `enableLimit` has `minLength < maxLength`
    (with `hertz = 0.0` for slack ropes without spring force), matching Box2D v3.2.0's
    solver rules.
  - Native `collideConnected` filtering (`false` default), strict parameter validation
    (`Physics2dError::InvalidJoint`), 10,000 create/destroy churn test, determinism check,
    and zero steady-state allocations (`zero_alloc2d`: 0 allocations across 240 frames).
- **Scene ECS `Joint2d` & save/load (`engine_app/src/joints2d.rs`, `physics2d.rs`, `player.rs`):**
  - Reflected `Joint2d` component (`JointKind2d`, shared `JointTarget::{Body, World}` and
    `JointDiagnostic`), authored on standalone entities decoupled from `Transform`
    hierarchy (supporting multiple joints between the same pair of bodies). Missing
    `body_b` in `Body` mode disables with `JointDiagnostic::MissingBodyB` rather than
    silently pinning to the static world.
  - Incremental `ScenePhysics2d::sync_joints` runs after `sync_colliders` and before
    `World2d::step`, detaching dependent joints before any body is destroyed or recreated.
    Zero extra work in scenes without `Joint2d`; zero steady-state allocations.
  - `ScenePhysics2d::save` / `restore` (wired into `Player` saves) persists dynamic body
    poses/velocities and each live joint's `BoundJoint2dFrame`, preserving exact rest
    frames and limits when loading saves taken at non-zero revolute angles or prismatic
    offsets. Live edits to limits, springs and collision policy also reuse the bound
    frame while the bodies, joint kind, anchors and axis stay the same. A moving
    slider therefore keeps the original zero when the user adjusts a stop.
- **Editor authoring (`engine_editor`):**
  - **Add → Physics → Joint 2D** and **Add Component → Joint2d** auto-fill `body_a` /
    `body_b` unparented; filtered inspector edits `Revolute` limits in degrees and
    `Prismatic` / `Distance` limits in metres; entity pickers and zero-alloc `Joint 2D
    Warning` diagnostics; XY-plane viewport gizmos and draggable Anchor A/B handles with
    Undo/Redo and cross-root duplication remap; Play/Stop parity and zero steady-state
    editor allocations verified on both RTX 4060 Ti and Radeon 2-CU.
