//! ECS 3D physics joints (`Joint`, `ScenePhysics::sync_joints`, E14.3 Stage 1 PR 2):
//! - All 5 joint kinds (Fixed, Point, Hinge, Distance, Slider), chain, pendulum, door,
//!   piston, rope, closed loop, multiple joints on the same pair of bodies.
//! - Explicit `JointTarget::Body` vs `JointTarget::World` (missing/deleted `body_b`
//!   disables with `MissingBodyB`, never silently anchors to the world).
//! - Body deletion and recreation, scene save/load roundtrip, prefab remapping.
//! - Save/load at non-zero hinge angle & non-zero slider offset preserving exact rest frames.
//! - Luau reflected field access & type definitions, determinism, and zero steady-state work.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use core::f32::consts::{FRAC_PI_2, FRAC_PI_4};
use engine_app::prelude::*;
use engine_app::script_types;
use engine_app::{Joint, JointDiagnostic, JointKind, JointTarget, ScenePhysics};
use engine_core::math::{Affine3A, Quat, Vec3};
use engine_ecs::{Entity, GlobalTransform, QueryState, Transform, World};
use engine_physics::ecs::{PhysicsPose, RigidBody};
use engine_physics::{BodyDesc, PhysicsBackend, PhysicsSettings, ShapeDesc};
use engine_save::{ApplyOptions, CaptureOptions, Encoding, apply_with, capture, decode, encode};
use engine_scene::{AssetId, LoadOptions, Prefabs, SaveOptions, SceneId, SceneRegistry};
use std::collections::HashMap;

const DT: f32 = 1.0 / 60.0;

fn deterministic_physics() -> ScenePhysics {
    ScenePhysics::new(&PhysicsSettings {
        threads: 0,
        ..PhysicsSettings::default()
    })
    .unwrap()
}

fn spawn_box_body(
    world: &mut World,
    physics: &mut ScenePhysics,
    half_extents: Vec3,
    transform: Transform,
    dynamic: bool,
    id: Option<&str>,
) -> Entity {
    let shape = physics
        .physics()
        .create_shape(&ShapeDesc::Box {
            half_extents: half_extents * transform.scale.abs(),
        })
        .unwrap();
    let mut desc = if dynamic {
        BodyDesc {
            allow_sleeping: false,
            ..BodyDesc::dynamic(shape, transform.translation)
        }
    } else {
        BodyDesc::fixed(shape, transform.translation)
    };
    desc.rotation = transform.rotation;
    let body = physics.physics().create_body(&desc).unwrap();
    let gt = Affine3A::from_scale_rotation_translation(
        transform.scale,
        transform.rotation,
        transform.translation,
    );
    let e = world.spawn((
        RigidBody::new(body),
        PhysicsPose::at(transform.translation, transform.rotation),
        transform,
        GlobalTransform(gt),
    ));
    if let Some(name) = id {
        world.insert(e, SceneId::named(name));
    }
    e
}

fn step_n(physics: &mut ScenePhysics, world: &mut World, n: u32) {
    for _ in 0..n {
        physics.sync_joints(world).unwrap();
        physics.step(world, DT).unwrap();
    }
    physics.interpolate(world, 1.0);
}

#[test]
fn chain_pendulum_closed_loop_and_multiple_joints_between_same_bodies() {
    let mut world = World::new();
    let mut physics = deterministic_physics();

    // 4-link chain hanging from world anchor (no Transform hierarchy coupling!).
    let mut links = Vec::new();
    for i in 0..4 {
        let e = spawn_box_body(
            &mut world,
            &mut physics,
            Vec3::new(0.4, 0.1, 0.1),
            Transform::from_xyz(0.4 + i as f32 * 0.8, 10.0, 0.0),
            true,
            None,
        );
        links.push(e);
    }
    // Standalone joint entities.
    let j0 = world.spawn((Joint::point_to_world(links[0], Vec3::new(-0.4, 0.0, 0.0)),));
    let mut chain_joints = vec![j0];
    for i in 1..4 {
        chain_joints.push(world.spawn((Joint::point(
            links[i],
            links[i - 1],
            Vec3::new(-0.4, 0.0, 0.0),
        ),)));
    }
    // Second independent joint between the SAME pair (links[1], links[0]) (multiple joints).
    let extra_joint = world.spawn((Joint {
        kind: JointKind::Distance,
        body_a: links[1],
        target: JointTarget::Body,
        body_b: links[0],
        anchor_a: Vec3::ZERO,
        anchor_b: Vec3::ZERO,
        auto_target_anchor: false,
        limits_enabled: true,
        min_limit: 0.0,
        max_limit: 2.0,
        ..Joint::default()
    },));

    let made = physics.sync_joints(&mut world).unwrap();
    assert_eq!(made, 5);
    assert_eq!(physics.active_joints(), 5);
    for &j in &chain_joints {
        assert_eq!(physics.joint_diagnostic(j), Some(JointDiagnostic::Active));
    }
    assert_eq!(
        physics.joint_diagnostic(extra_joint),
        Some(JointDiagnostic::Active)
    );

    step_n(&mut physics, &mut world, 90);
    // Steady-state sync_joints does nothing.
    assert_eq!(physics.sync_joints(&mut world).unwrap(), 0);

    // Every link stayed connected to the chain and swung down below y = 10.
    let top_pos = world.get::<Transform>(links[0]).unwrap().translation;
    let tip_pos = world.get::<Transform>(links[3]).unwrap().translation;
    assert!(tip_pos.y < 9.5, "chain should swing down: tip={tip_pos}");
    assert!(
        (top_pos - Vec3::new(0.0, 10.0, 0.0)).length() < 0.55,
        "top link drifted from world pivot: {top_pos}"
    );

    // Removing the extra joint leaves the 4 chain joints intact.
    world.despawn(extra_joint);
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(physics.active_joints(), 4);
    assert_eq!(physics.joint_diagnostic(extra_joint), None);
}

#[test]
fn missing_body_b_disables_joint_and_never_anchors_to_world() {
    let mut world = World::new();
    let mut physics = deterministic_physics();
    let a = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::splat(0.3),
        Transform::from_xyz(0.0, 5.0, 0.0),
        true,
        None,
    );
    let b = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::splat(0.3),
        Transform::from_xyz(0.0, 6.0, 0.0),
        false,
        None,
    );
    let joint = world.spawn((Joint::fixed(a, b),));
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(
        physics.joint_diagnostic(joint),
        Some(JointDiagnostic::Active)
    );

    // Held up by static body `b`.
    step_n(&mut physics, &mut world, 20);
    let y_held = world.get::<Transform>(a).unwrap().translation.y;
    assert!(
        (y_held - 5.0).abs() < 0.05,
        "a should stay held: y={y_held}"
    );

    // Delete `b` (despawn entity + destroy its body): joint MUST disable with MissingBodyB
    // and `a` MUST fall freely — NEVER silently anchor `a` to the world!
    let b_body = world.get::<RigidBody>(b).unwrap().body();
    world.despawn(b);
    physics.sync_joints(&mut world).unwrap();
    physics.physics().destroy_body(b_body);

    assert_eq!(
        physics.joint_diagnostic(joint),
        Some(JointDiagnostic::MissingBodyB)
    );
    assert_eq!(physics.active_joints(), 0);
    step_n(&mut physics, &mut world, 30);
    let y_fallen = world.get::<Transform>(a).unwrap().translation.y;
    assert!(
        y_fallen < 4.0,
        "deleting body_b must let body_a fall instead of anchoring it to the world: y={y_fallen}"
    );
}

#[test]
fn joint_sync_preserves_game_removals_and_prunes_diagnostics_after_clear() {
    let mut world = World::new();
    let mut physics = deterministic_physics();
    world.track_removals::<RigidBody>();
    let a = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::splat(0.3),
        Transform::IDENTITY,
        true,
        None,
    );
    let joint = world.spawn((Joint::fixed_to_world(a),));
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(physics.active_joints(), 1);
    world.remove::<RigidBody>(a);
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(physics.active_joints(), 0);
    assert_eq!(
        physics.joint_diagnostic(joint),
        Some(JointDiagnostic::BodyAHasNoPhysics)
    );
    let mut removed = Vec::new();
    world.drain_removed::<RigidBody>(|e| removed.push(e));
    assert_eq!(removed, [a]);
    world.clear();
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(physics.joint_diagnostic(joint), None);
}

#[test]
fn body_removal_recreation_and_diagnostics() {
    let mut world = World::new();
    let mut physics = deterministic_physics();
    let a = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::splat(0.3),
        Transform::from_xyz(0.0, 5.0, 0.0),
        true,
        None,
    );
    let b = world.spawn((Transform::from_translation(Vec3::new(0.0, 6.0, 0.0)),));
    let j = world.spawn((Joint::fixed(a, b),));

    // `b` exists but has no physics body yet -> BodyBHasNoPhysics.
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(
        physics.joint_diagnostic(j),
        Some(JointDiagnostic::BodyBHasNoPhysics)
    );
    assert_eq!(physics.active_joints(), 0);

    // Add a physics body to `b` -> joint automatically binds on next sync_joints!
    let shape = physics
        .physics()
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.3),
        })
        .unwrap();
    let b_id = physics
        .physics()
        .create_body(&BodyDesc::fixed(shape, Vec3::new(0.0, 6.0, 0.0)))
        .unwrap();
    world.insert(b, RigidBody::new(b_id));
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(physics.joint_diagnostic(j), Some(JointDiagnostic::Active));
    assert_eq!(physics.active_joints(), 1);

    // Replace `b`'s RigidBody with a new body -> old constraint destroyed, rebinds cleanly.
    let old_constraint = physics.joint_constraint(j).unwrap();
    let b_id2 = physics
        .physics()
        .create_body(&BodyDesc::fixed(shape, Vec3::new(0.0, 6.0, 0.0)))
        .unwrap();
    world.insert(b, RigidBody::new(b_id2));
    physics.sync_joints(&mut world).unwrap();
    physics.physics().destroy_body(b_id);
    assert_eq!(physics.joint_diagnostic(j), Some(JointDiagnostic::Active));
    assert_ne!(physics.joint_constraint(j).unwrap(), old_constraint);

    // SameBody & DegenerateAxis & Disabled diagnostics.
    let same = world.spawn((Joint::fixed(a, a),));
    let bad_axis = world.spawn((Joint::hinge_to_world(a, Vec3::ZERO, Vec3::ZERO),));
    let disabled = world.spawn((Joint {
        enabled: false,
        ..Joint::fixed_to_world(a)
    },));
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(
        physics.joint_diagnostic(same),
        Some(JointDiagnostic::SameBody)
    );
    assert_eq!(
        physics.joint_diagnostic(bad_axis),
        Some(JointDiagnostic::DegenerateAxis)
    );
    assert_eq!(
        physics.joint_diagnostic(disabled),
        Some(JointDiagnostic::Disabled)
    );
}

#[test]
fn save_load_at_nonzero_hinge_angle_preserves_rest_frame_and_limits() {
    // Door starts closed (0 deg) with limits [0, +pi/2] around +Y.
    let mut world = World::new();
    let mut physics = deterministic_physics();
    physics.physics().set_gravity(Vec3::ZERO);

    let door = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::new(0.5, 1.0, 0.05),
        Transform::from_xyz(0.5, 1.0, 0.0),
        true,
        Some("door"),
    );
    let hinge_entity = world.spawn((
        SceneId::named("door_hinge"),
        Joint {
            limits_enabled: true,
            min_limit: 0.0,
            max_limit: FRAC_PI_2,
            ..Joint::hinge_to_world(door, Vec3::new(-0.5, 0.0, 0.0), Vec3::Y)
        },
    ));
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(
        physics.joint_diagnostic(hinge_entity),
        Some(JointDiagnostic::Active)
    );

    // Swing door partway open (~45 deg: Jolt theta ~ +pi/4 -> body1 rotated by -pi/4 around Y).
    let door_body = world.get::<RigidBody>(door).unwrap().body();
    physics
        .physics()
        .set_velocity(door_body, Vec3::ZERO, Vec3::new(0.0, -10.0, 0.0));
    for _ in 0..18 {
        physics.step(&mut world, DT).unwrap();
    }
    physics.interpolate(&mut world, 1.0);
    let rot_at_save = world.get::<Transform>(door).unwrap().rotation;
    let dir_at_save = rot_at_save * Vec3::X;
    let angle_at_save = -((-dir_at_save.z).atan2(dir_at_save.x));
    assert!(
        angle_at_save > 0.45 && angle_at_save < 1.2,
        "door should be partway open at save time: {angle_at_save} rad"
    );

    // Capture full ECS + ScenePhysics save (including bound joint reference frames!).
    let mut image = capture(&world, &CaptureOptions::default());
    physics.save(&world, &mut image);
    let bytes = encode(
        &image,
        Encoding::Text,
        &engine_save::SaveHeader {
            slot: String::from("door-test"),
            ..engine_save::SaveHeader::default()
        },
    )
    .unwrap();
    let loaded = decode(&bytes).unwrap();

    // Load into a BRAND NEW World + ScenePhysics (simulating full restart + load)!
    let mut world2 = World::new();
    let mut physics2 = deterministic_physics();
    physics2.physics().set_gravity(Vec3::ZERO);
    // Recreate level entity `door` at its initial closed pose (like loading the level first).
    let door2 = spawn_box_body(
        &mut world2,
        &mut physics2,
        Vec3::new(0.5, 1.0, 0.05),
        Transform::from_xyz(0.5, 1.0, 0.0),
        true,
        Some("door"),
    );
    let hinge2 = world2.spawn((
        SceneId::named("door_hinge"),
        Joint {
            limits_enabled: true,
            min_limit: 0.0,
            max_limit: FRAC_PI_2,
            ..Joint::hinge_to_world(door2, Vec3::new(-0.5, 0.0, 0.0), Vec3::Y)
        },
    ));
    apply_with(&mut world2, &loaded, &ApplyOptions::default()).unwrap();
    physics2.restore(&mut world2, &loaded).unwrap();
    assert_eq!(
        physics2.joint_diagnostic(hinge2),
        Some(JointDiagnostic::Active)
    );

    // Push the reloaded door hard toward open: it MUST stop at the original +pi/2 (90 deg),
    // NOT at angle_at_save + pi/2 (~135 deg)!
    let door2_body = world2.get::<RigidBody>(door2).unwrap().body();
    physics2
        .physics()
        .set_velocity(door2_body, Vec3::ZERO, Vec3::new(0.0, -8.0, 0.0));
    step_n(&mut physics2, &mut world2, 60);

    let rot_after = world2.get::<Transform>(door2).unwrap().rotation;
    let dir_after = rot_after * Vec3::X;
    let final_angle = -((-dir_after.z).atan2(dir_after.x));
    assert!(
        (final_angle - FRAC_PI_2).abs() < 0.1,
        "reloaded door must stop at original +pi/2 (not shifted by save angle {angle_at_save}): got {final_angle}"
    );
}

#[test]
fn save_load_at_nonzero_slider_offset_preserves_rest_limits() {
    let mut world = World::new();
    let mut physics = deterministic_physics();
    physics.physics().set_gravity(Vec3::new(0.0, -9.81, 0.0));

    let frame = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::splat(0.25),
        Transform::from_xyz(0.0, 5.0, 0.0),
        false,
        Some("frame"),
    );
    let piston = spawn_box_body(
        &mut world,
        &mut physics,
        Vec3::splat(0.25),
        Transform::from_xyz(0.0, 5.0, 0.0),
        true,
        Some("piston"),
    );
    let slider = world.spawn((
        SceneId::named("piston_slider"),
        Joint {
            limits_enabled: true,
            min_limit: -1.5,
            max_limit: 0.5,
            ..Joint::slider(frame, piston, Vec3::ZERO, Vec3::Y)
        },
    ));
    physics.sync_joints(&mut world).unwrap();
    assert_eq!(
        physics.joint_diagnostic(slider),
        Some(JointDiagnostic::Active)
    );

    // Let piston fall partway (~0.5 m down).
    step_n(&mut physics, &mut world, 20);
    let y_save = world.get::<Transform>(piston).unwrap().translation.y;
    assert!(
        y_save < 4.7 && y_save > 3.7,
        "piston should be partway down at save time: y={y_save}"
    );

    let mut image = capture(&world, &CaptureOptions::default());
    physics.save(&world, &mut image);
    let bytes = encode(
        &image,
        Encoding::Binary,
        &engine_save::SaveHeader::default(),
    )
    .unwrap();
    let loaded = decode(&bytes).unwrap();

    // Reload into a fresh world + physics.
    let mut world2 = World::new();
    let mut physics2 = deterministic_physics();
    let frame2 = spawn_box_body(
        &mut world2,
        &mut physics2,
        Vec3::splat(0.25),
        Transform::from_xyz(0.0, 5.0, 0.0),
        false,
        Some("frame"),
    );
    let piston2 = spawn_box_body(
        &mut world2,
        &mut physics2,
        Vec3::splat(0.25),
        Transform::from_xyz(0.0, 5.0, 0.0),
        true,
        Some("piston"),
    );
    let _slider2 = world2.spawn((
        SceneId::named("piston_slider"),
        Joint {
            limits_enabled: true,
            min_limit: -1.5,
            max_limit: 0.5,
            ..Joint::slider(frame2, piston2, Vec3::ZERO, Vec3::Y)
        },
    ));
    apply_with(&mut world2, &loaded, &ApplyOptions::default()).unwrap();
    physics2.restore(&mut world2, &loaded).unwrap();

    // Let piston finish falling: must stop at original y = 5.0 - 1.5 = 3.5 (NOT y_save - 1.5!).
    step_n(&mut physics2, &mut world2, 120);
    let y_final = world2.get::<Transform>(piston2).unwrap().translation.y;
    assert!(
        (y_final - 3.5).abs() < 0.06,
        "reloaded piston must stop at original y=3.5 (saved at {y_save}), got {y_final}"
    );
}

#[test]
fn scene_text_roundtrip_and_prefab_entity_remapping() {
    let mut world = World::new();
    let a = world.spawn((
        SceneId::named("body_a"),
        Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
    ));
    let b = world.spawn((
        SceneId::named("body_b"),
        Transform::from_translation(Vec3::new(1.0, 2.0, 0.0)),
    ));
    let _j = world.spawn((
        SceneId::named("joint_ab"),
        Joint {
            kind: JointKind::Hinge,
            body_a: a,
            target: JointTarget::Body,
            body_b: b,
            anchor_a: Vec3::new(0.5, 0.0, 0.0),
            axis: Vec3::Z,
            limits_enabled: true,
            min_limit: -FRAC_PI_4,
            max_limit: FRAC_PI_4,
            spring_frequency: 4.0,
            spring_damping: 0.5,
            ..Joint::default()
        },
    ));
    let registry = SceneRegistry::from_program();
    let mut text = String::new();
    engine_scene::save(&mut world, &registry, &mut text).unwrap();

    // Load into a fresh world: body_a and body_b refs must remap to the loaded entities.
    let mut world2 = World::new();
    let report = engine_scene::load(&mut world2, &registry, &text).unwrap();
    assert!(
        report.warnings.is_empty(),
        "warnings: {:?}",
        report.warnings
    );

    let mut id_query = QueryState::<(Entity, &SceneId)>::new(&mut world2);
    let by_id: HashMap<SceneId, Entity> = id_query
        .iter_readonly(&world2)
        .map(|(e, &id)| (id, e))
        .collect();
    let a2 = by_id[&SceneId::named("body_a")];
    let b2 = by_id[&SceneId::named("body_b")];
    let j2 = by_id[&SceneId::named("joint_ab")];
    let loaded_joint = *world2.get::<Joint>(j2).unwrap();
    assert_eq!(loaded_joint.body_a, a2);
    assert_eq!(loaded_joint.body_b, b2);
    assert_eq!(loaded_joint.target, JointTarget::Body);
    assert_eq!(loaded_joint.kind, JointKind::Hinge);
    assert!((loaded_joint.spring_frequency - 4.0).abs() < 1e-5);

    // If body_b is missing from the scene text, engine_scene resolves body_b to
    // Entity::NULL while target stays Body -> ScenePhysics must disable with MissingBodyB
    // rather than silently attaching body_a to the static world!
    let broken_text = text.replace(
        &format!("@{}", SceneId::named("body_b")),
        "@0000000000000000000000000000dead",
    );
    let mut broken_world = World::new();
    let broken_report = engine_scene::load(&mut broken_world, &registry, &broken_text).unwrap();
    assert!(
        !broken_report.warnings.is_empty(),
        "missing entity ref should produce a scene load warning"
    );
    let mut broken_physics = deterministic_physics();
    let mut bq = QueryState::<(Entity, &SceneId)>::new(&mut broken_world);
    let broken_by_id: HashMap<SceneId, Entity> = bq
        .iter_readonly(&broken_world)
        .map(|(e, &id)| (id, e))
        .collect();
    let broken_a = broken_by_id[&SceneId::named("body_a")];
    let broken_j = broken_by_id[&SceneId::named("joint_ab")];
    let box_s = broken_physics
        .physics()
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.3),
        })
        .unwrap();
    let ba_id = broken_physics
        .physics()
        .create_body(&BodyDesc::dynamic(box_s, Vec3::new(0.0, 2.0, 0.0)))
        .unwrap();
    broken_world.insert(broken_a, RigidBody::new(ba_id));
    broken_physics.sync_joints(&mut broken_world).unwrap();
    assert_eq!(
        broken_physics.joint_diagnostic(broken_j),
        Some(JointDiagnostic::MissingBodyB)
    );
    assert_eq!(broken_physics.active_joints(), 0);

    // Prefab instantiation: two instances of the same prefab must remap their Joint's
    // body_a/body_b independently to each instance's own bodies!
    struct MemPrefabs(AssetId, String);
    impl Prefabs for MemPrefabs {
        fn text(&self, prefab: AssetId, _path: &str) -> Result<String, String> {
            if prefab == self.0 {
                Ok(self.1.clone())
            } else {
                Err(String::from("missing"))
            }
        }
    }
    let prefab_id = AssetId::new();
    let mut prefab_text = String::new();
    engine_scene::save_with(
        &mut world,
        &registry,
        &SaveOptions {
            id: Some(prefab_id),
            assets: None,
            prefabs: None,
        },
        &mut prefab_text,
    )
    .unwrap();
    let scene_with_two_instances = format!(
        "[scene version=1]\n\n\
         [instance {}]\n\
         prefab = asset(\"hinge.scene\", {prefab_id})\n\n\
         [instance {}]\n\
         prefab = asset(\"hinge.scene\", {prefab_id})\n",
        SceneId::named("inst_1"),
        SceneId::named("inst_2"),
    );
    let mut world3 = World::new();
    let prefabs = MemPrefabs(prefab_id, prefab_text);
    let rep3 = engine_scene::load_with(
        &mut world3,
        &registry,
        &scene_with_two_instances,
        &LoadOptions {
            prefabs: Some(&prefabs),
        },
    )
    .unwrap();
    assert!(
        rep3.warnings.is_empty(),
        "prefab warnings: {:?}",
        rep3.warnings
    );
    let mut jq = QueryState::<&Joint>::new(&mut world3);
    let joints: Vec<Joint> = jq.iter_readonly(&world3).copied().collect();
    assert_eq!(joints.len(), 2);
    assert_ne!(joints[0].body_a, Entity::NULL);
    assert_ne!(joints[0].body_b, Entity::NULL);
    assert_ne!(joints[1].body_a, Entity::NULL);
    assert_ne!(joints[1].body_b, Entity::NULL);
    assert_ne!(joints[0].body_a, joints[1].body_a);
    assert_ne!(joints[0].body_b, joints[1].body_b);
}

#[test]
fn script_types_include_joint_and_luau_reflected_fields_work() {
    let defs = script_types::definitions();
    assert!(
        defs.contains("declare extern type Joint"),
        "missing Joint in .d.luau"
    );
    assert!(defs.contains("body_a: Entity"), "missing body_a: Entity");
    assert!(defs.contains("body_b: Entity"), "missing body_b: Entity");
    assert!(
        defs.contains("\"Fixed\"") && defs.contains("\"Hinge\"") && defs.contains("\"Slider\""),
        "missing JointKind union in .d.luau"
    );
    assert!(
        defs.contains("\"Body\"") && defs.contains("\"World\""),
        "missing JointTarget union in .d.luau"
    );

    // Run a real Luau script that reads & mutates Joint fields through reflection inside
    // Player with own_physics enabled, and verifies ScenePhysics applies the edit!
    struct Still;
    impl Game for Still {
        fn tick(&mut self, _world: &mut World, _dt: f32) {}
    }
    let dir = std::env::temp_dir().join(format!("ofelia-joint-luau-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/release.luau"),
        r#"local Release = component("Release", { ticks = 0 })
function Release.on_tick(self, _dt)
    self.ticks += 1
    if self.ticks == 3 then
        local j = self.Joint
        assert(j.kind == "Fixed")
        assert(j.target == "World")
        j.enabled = false
    end
end
return Release
"#,
    )
    .unwrap();
    let settings = PlayerSettings {
        title: String::from("joint luau test"),
        window: Window::Offscreen {
            width: 64,
            height: 64,
        },
        project: Some(dir.clone()),
        physics: Some(PhysicsSettings {
            threads: 0,
            ..PhysicsSettings::default()
        }),
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        tick_hz: 60.0,
        ..PlayerSettings::default()
    };
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let mut player = match Player::new(&settings) {
        Ok(p) => p,
        Err(e) if !required => {
            println!("skipping Luau runtime check (no GPU): {e}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("GPU required: {e}"),
    };
    let shape = player
        .physics_mut()
        .unwrap()
        .physics()
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.3),
        })
        .unwrap();
    let body = player
        .physics_mut()
        .unwrap()
        .physics()
        .create_body(&BodyDesc {
            allow_sleeping: false,
            ..BodyDesc::dynamic(shape, Vec3::new(0.0, 5.0, 0.0))
        })
        .unwrap();
    let box_entity = player.world_mut().spawn((
        RigidBody::new(body),
        PhysicsPose::at(Vec3::new(0.0, 5.0, 0.0), Quat::IDENTITY),
        Transform::from_xyz(0.0, 5.0, 0.0),
        GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, 5.0, 0.0))),
    ));
    let joint_entity = player
        .world_mut()
        .spawn((Joint::fixed_to_world(box_entity),));
    assert!(player.add_script(joint_entity, "Release"));
    player.set_frame_time(Some(f64::from(DT)));
    let mut game = Still;
    // First 2 ticks: fixed to world, stays at y = 5.0.
    player.frame(&mut game).unwrap();
    player.frame(&mut game).unwrap();
    assert_eq!(player.physics().unwrap().active_joints(), 1);
    assert!(
        (player
            .world_mut()
            .get::<Transform>(box_entity)
            .unwrap()
            .translation
            .y
            - 5.0)
            .abs()
            < 0.05
    );
    // Tick 3: Luau sets `self.Joint.enabled = false` -> sync_joints disables it on that tick!
    for _ in 0..30 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.physics().unwrap().active_joints(), 0);
    assert_eq!(
        player.physics().unwrap().joint_diagnostic(joint_entity),
        Some(JointDiagnostic::Disabled)
    );
    let y_after = player
        .world_mut()
        .get::<Transform>(box_entity)
        .unwrap()
        .translation
        .y;
    assert!(
        y_after < 4.0,
        "box should fall once Luau disables Joint: y={y_after}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ecs_joints_are_deterministic_and_zero_cost_when_absent() {
    let run = || {
        let mut world = World::new();
        let mut physics = deterministic_physics();
        let a = spawn_box_body(
            &mut world,
            &mut physics,
            Vec3::splat(0.3),
            Transform::from_xyz(0.0, 5.0, 0.0),
            false,
            None,
        );
        let b = spawn_box_body(
            &mut world,
            &mut physics,
            Vec3::splat(0.3),
            Transform::from_xyz(1.0, 5.0, 0.0),
            true,
            None,
        );
        world.spawn((Joint {
            limits_enabled: true,
            min_limit: -1.0,
            max_limit: 1.0,
            spring_frequency: 3.0,
            spring_damping: 0.4,
            ..Joint::hinge(a, b, Vec3::new(0.5, 0.0, 0.0), Vec3::Z)
        },));
        step_n(&mut physics, &mut world, 60);
        physics.backend().state_hash()
    };
    assert_eq!(
        run(),
        run(),
        "ECS joint simulation must be bit-exact deterministic"
    );

    // Scene without any Joint entities: zero constraints, zero sync_joints work.
    let mut empty_world = World::new();
    let mut empty_physics = deterministic_physics();
    for _ in 0..30 {
        assert_eq!(empty_physics.sync_joints(&mut empty_world).unwrap(), 0);
    }
    assert_eq!(empty_physics.active_joints(), 0);
    assert_eq!(empty_physics.backend().live_constraints(), 0);
}
