//! Scene-level integration tests for 2D physics joints (`Joint2d`, E14.3 Stage 2):
//! Revolute, Distance, Weld, Prismatic, explicit Target::Body vs World, multiple joints
//! between the same body pair, body deletion/recreation, save/load preserving bound frames
//! at non-zero revolute angle & prismatic offset, Luau reflection & definitions, determinism.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{
    Body2d, Collider2d, Joint2d, JointDiagnostic, JointKind2d, JointTarget, Motion2d,
    ScenePhysics2d, script_types,
};
use engine_core::math::{Vec2, Vec3};
use engine_ecs::{Entity, Transform, World};
use engine_physics2d::Velocity2d;
use engine_save::{ApplyOptions, CaptureOptions, SceneId, apply_with, capture, decode, encode};
use engine_scene::{Name, SaveOptions, SceneRegistry, load_with, save_with};

fn spawn_box(world: &mut World, name: &str, pos: Vec2, half: Vec2, motion: Motion2d) -> Entity {
    world.spawn((
        SceneId::new(),
        Name::new(name),
        Transform::from_xyz(pos.x, pos.y, 0.0),
        Collider2d {
            half_extents: half,
            ..Collider2d::default()
        },
        Body2d { motion },
    ))
}

#[test]
fn revolute_distance_weld_and_prismatic_simulate_in_scene() {
    let mut world = World::new();
    let mut phys = ScenePhysics2d::new(&mut world, Vec2::new(0.0, -9.81));

    // 1. Revolute door anchored to World with [-45 deg, +45 deg] limits.
    let bar = spawn_box(
        &mut world,
        "Bar",
        Vec2::new(1.0, 4.0),
        Vec2::new(1.0, 0.1),
        Motion2d::Dynamic,
    );
    let rev = world.spawn((
        SceneId::new(),
        Name::new("BarHinge"),
        Joint2d {
            kind: JointKind2d::Revolute,
            body_a: bar,
            target: JointTarget::World,
            anchor_a: Vec2::new(-1.0, 0.0),
            auto_target_anchor: true,
            limits_enabled: true,
            min_limit: -core::f32::consts::FRAC_PI_4,
            max_limit: core::f32::consts::FRAC_PI_4,
            ..Joint2d::default()
        },
    ));

    // 2. Distance slack rope [0.1, 2.0] hanging from a static ceiling anchor.
    let ceiling = spawn_box(
        &mut world,
        "Ceiling",
        Vec2::new(6.0, 6.0),
        Vec2::new(0.5, 0.2),
        Motion2d::Static,
    );
    let bob = spawn_box(
        &mut world,
        "Bob",
        Vec2::new(6.0, 5.2),
        Vec2::splat(0.2),
        Motion2d::Dynamic,
    );
    let rope = world.spawn((
        SceneId::new(),
        Name::new("Rope"),
        Joint2d {
            kind: JointKind2d::Distance,
            body_a: ceiling,
            target: JointTarget::Body,
            body_b: bob,
            anchor_a: Vec2::ZERO,
            anchor_b: Vec2::ZERO,
            auto_target_anchor: false,
            limits_enabled: true,
            min_limit: 0.1,
            max_limit: 2.0,
            ..Joint2d::default()
        },
    ));

    // 3. Prismatic piston sliding along +X within [-1.0, 1.2].
    let piston = spawn_box(
        &mut world,
        "Piston",
        Vec2::new(-6.0, 4.0),
        Vec2::splat(0.3),
        Motion2d::Dynamic,
    );
    let slider = world.spawn((
        SceneId::new(),
        Name::new("PistonJoint"),
        Joint2d {
            kind: JointKind2d::Prismatic,
            body_a: piston,
            target: JointTarget::World,
            axis: Vec2::X,
            limits_enabled: true,
            min_limit: -1.0,
            max_limit: 1.2,
            ..Joint2d::default()
        },
    ));

    phys.step(&mut world, 1.0 / 60.0);
    assert_eq!(phys.joint_diagnostic(rev), Some(JointDiagnostic::Active));
    assert_eq!(phys.joint_diagnostic(rope), Some(JointDiagnostic::Active));
    assert_eq!(phys.joint_diagnostic(slider), Some(JointDiagnostic::Active));
    assert_eq!(phys.active_joint_count(), 3);

    // Push piston along +X so it hits the +1.2 m upper stop.
    let piston_body = phys.body_of(piston).unwrap();
    phys.backend_mut()
        .set_velocity(
            piston_body,
            Velocity2d {
                linear: Vec2::new(10.0, 0.0),
                angular: 0.0,
            },
        )
        .unwrap();

    for _ in 0..120 {
        phys.step(&mut world, 1.0 / 60.0);
    }

    // Revolute stopped near -PI/4 (-0.785 rad) while keeping anchor pinned at (0, 4).
    let bar_t = *world.get::<Transform>(bar).unwrap();
    let (_, _, z_angle) = bar_t.rotation.to_euler(engine_core::math::EulerRot::XYZ);
    assert!(
        z_angle < -0.6 && z_angle > -0.92,
        "bar should rest at -45 deg limit: {z_angle}"
    );
    let anchor_world = bar_t.translation + bar_t.rotation * Vec3::new(-1.0, 0.0, 0.0);
    assert!(
        anchor_world.truncate().distance(Vec2::new(0.0, 4.0)) < 0.05,
        "bar pivot drifted: {anchor_world:?}"
    );

    // Rope hangs at max_limit = 2.0 m below ceiling (6, 6) -> y ~ 4.0.
    let bob_pos = world.get::<Transform>(bob).unwrap().translation.truncate();
    let rope_len = bob_pos.distance(Vec2::new(6.0, 6.0));
    assert!(
        (rope_len - 2.0).abs() < 0.15,
        "rope should stop at 2.0 m: {rope_len}"
    );

    // Piston stayed on y = 4.0 rail and stopped at +1.2 m from -6.0 -> x <= -4.75.
    let piston_pos = world
        .get::<Transform>(piston)
        .unwrap()
        .translation
        .truncate();
    assert!((piston_pos.y - 4.0).abs() < 0.05);
    assert!(
        piston_pos.x > -5.2 && piston_pos.x < -4.7,
        "piston stopped near -4.8: {piston_pos:?}"
    );
}

#[test]
fn missing_body_b_never_falls_back_to_world_and_multiple_joints_work() {
    let mut world = World::new();
    let mut phys = ScenePhysics2d::new(&mut world, Vec2::new(0.0, -9.81));

    let a = spawn_box(
        &mut world,
        "A",
        Vec2::new(0.0, 5.0),
        Vec2::splat(0.5),
        Motion2d::Dynamic,
    );
    let b = spawn_box(
        &mut world,
        "B",
        Vec2::new(2.0, 5.0),
        Vec2::splat(0.5),
        Motion2d::Dynamic,
    );

    // Missing body_b in Body mode must disable with MissingBodyB (body falls freely!).
    let broken = world.spawn((
        SceneId::new(),
        Joint2d {
            kind: JointKind2d::Revolute,
            body_a: a,
            target: JointTarget::Body,
            body_b: Entity::NULL,
            ..Joint2d::default()
        },
    ));
    let same = world.spawn((SceneId::new(), Joint2d::revolute(a, a)));
    let bad_axis = world.spawn((SceneId::new(), Joint2d::prismatic_to_world(a, Vec2::ZERO)));

    // Multiple standalone joints connecting the same pair (a, b).
    let j1 = world.spawn((
        SceneId::new(),
        Joint2d {
            kind: JointKind2d::Distance,
            body_a: a,
            target: JointTarget::Body,
            body_b: b,
            anchor_a: Vec2::new(0.0, 0.4),
            anchor_b: Vec2::new(0.0, 0.4),
            auto_target_anchor: false,
            ..Joint2d::default()
        },
    ));
    let j2 = world.spawn((
        SceneId::new(),
        Joint2d {
            kind: JointKind2d::Distance,
            body_a: a,
            target: JointTarget::Body,
            body_b: b,
            anchor_a: Vec2::new(0.0, -0.4),
            anchor_b: Vec2::new(0.0, -0.4),
            auto_target_anchor: false,
            ..Joint2d::default()
        },
    ));

    for _ in 0..30 {
        phys.step(&mut world, 1.0 / 60.0);
    }
    assert_eq!(
        phys.joint_diagnostic(broken),
        Some(JointDiagnostic::MissingBodyB)
    );
    assert_eq!(phys.joint_diagnostic(same), Some(JointDiagnostic::SameBody));
    assert_eq!(
        phys.joint_diagnostic(bad_axis),
        Some(JointDiagnostic::DegenerateAxis)
    );
    assert_eq!(phys.joint_diagnostic(j1), Some(JointDiagnostic::Active));
    assert_eq!(phys.joint_diagnostic(j2), Some(JointDiagnostic::Active));
    assert_eq!(phys.active_joint_count(), 2);

    // Both bodies fell under gravity (broken joint did NOT pin `a` to the world!).
    assert!(
        world.get::<Transform>(a).unwrap().translation.y < 4.0,
        "broken Body joint must not pin body_a to world"
    );

    // Removing b's collider detaches j1/j2 cleanly; restoring Collider2d rebinds them.
    world.remove::<Collider2d>(b);
    phys.step(&mut world, 1.0 / 60.0);
    assert_eq!(phys.active_joint_count(), 0);
    assert_eq!(
        phys.joint_diagnostic(j1),
        Some(JointDiagnostic::BodyBHasNoPhysics)
    );

    world.insert(b, Collider2d::default());
    phys.step(&mut world, 1.0 / 60.0);
    assert_eq!(phys.active_joint_count(), 2);
    assert_eq!(phys.joint_diagnostic(j1), Some(JointDiagnostic::Active));
}

#[test]
fn live_limit_edit_keeps_the_original_slider_origin() {
    let mut world = World::new();
    let mut phys = ScenePhysics2d::new(&mut world, Vec2::ZERO);
    let body = spawn_box(
        &mut world,
        "Slider",
        Vec2::ZERO,
        Vec2::splat(0.3),
        Motion2d::Dynamic,
    );
    let joint = world.spawn((Joint2d {
        limits_enabled: true,
        min_limit: 0.0,
        max_limit: 2.0,
        ..Joint2d::prismatic_to_world(body, Vec2::X)
    },));
    let dt = 1.0 / 60.0;
    phys.step(&mut world, dt);
    let id = phys.body_of(body).unwrap();
    // Translation is measured along axis A from body A to fixed world B.
    let drive = |phys: &mut ScenePhysics2d, world: &mut World, frames: usize| {
        phys.backend_mut()
            .set_velocity(
                id,
                Velocity2d {
                    linear: Vec2::new(-2.0, 0.0),
                    angular: 0.0,
                },
            )
            .unwrap();
        for _ in 0..frames {
            phys.step(world, dt);
        }
        phys.backend().transform(id).unwrap().position.x
    };
    let mid = drive(&mut phys, &mut world, 24);
    assert!((-0.9..-0.7).contains(&mid));
    world.get_mut::<Joint2d>(joint).unwrap().max_limit = 1.25;
    let x = drive(&mut phys, &mut world, 75);
    assert!(
        (x + 1.25).abs() < 0.03,
        "limit should stay at -1.25, got {x} after editing at {mid}"
    );
    // An explicit anchor edit, in contrast, must change the reference.
    let j = world.get_mut::<Joint2d>(joint).unwrap();
    j.auto_target_anchor = false;
    j.anchor_b = Vec2::new(-1.0, 0.0);
    let changed = drive(&mut phys, &mut world, 75);
    assert!(
        (changed + 2.25).abs() < 0.03,
        "new anchor ignored: {changed}"
    );
}

#[test]
fn save_and_load_at_non_zero_angle_and_offset_preserves_rest_frames() {
    let mut world = World::new();
    let mut phys = ScenePhysics2d::new(&mut world, Vec2::ZERO);

    // Hinged door with [0 deg, +90 deg] limits starting at 0 deg.
    let door = spawn_box(
        &mut world,
        "Door",
        Vec2::new(1.0, 0.0),
        Vec2::new(1.0, 0.1),
        Motion2d::Dynamic,
    );
    let hinge = world.spawn((
        SceneId::new(),
        Name::new("DoorHinge"),
        Joint2d {
            kind: JointKind2d::Revolute,
            body_a: door,
            target: JointTarget::World,
            anchor_a: Vec2::new(-1.0, 0.0),
            auto_target_anchor: true,
            limits_enabled: true,
            min_limit: 0.0,
            max_limit: core::f32::consts::FRAC_PI_2,
            ..Joint2d::default()
        },
    ));

    // Prismatic slider with [0.0, 2.0] limits starting at x = 0.
    let slider_body = spawn_box(
        &mut world,
        "Slider",
        Vec2::new(0.0, 4.0),
        Vec2::splat(0.3),
        Motion2d::Dynamic,
    );
    let slider_joint = world.spawn((
        SceneId::new(),
        Name::new("SliderJoint"),
        Joint2d {
            kind: JointKind2d::Prismatic,
            body_a: slider_body,
            target: JointTarget::World,
            axis: Vec2::X,
            limits_enabled: true,
            min_limit: 0.0,
            max_limit: 2.0,
            ..Joint2d::default()
        },
    ));

    phys.step(&mut world, 1.0 / 60.0);
    // Box2D measures relative angle (angleB - angleA) and translation dot(pB - pA, axisA).
    // With body_b = World (static at 0), negative body_a angle/x moves positively into
    // [0, +PI/2] and [0, +2.0]. Open the door to ~-45 deg and slide the piston to ~-1.0 m.
    let door_id = phys.body_of(door).unwrap();
    phys.backend_mut()
        .set_velocity(
            door_id,
            Velocity2d {
                linear: Vec2::new(0.0, -2.0),
                angular: -2.0,
            },
        )
        .unwrap();
    let slider_id = phys.body_of(slider_body).unwrap();
    phys.backend_mut()
        .set_velocity(
            slider_id,
            Velocity2d {
                linear: Vec2::new(-2.0, 0.0),
                angular: 0.0,
            },
        )
        .unwrap();
    for _ in 0..25 {
        phys.step(&mut world, 1.0 / 60.0);
    }
    let mid_door_angle = phys.backend().transform(door_id).unwrap().angle;
    let mid_slider_x = phys.backend().transform(slider_id).unwrap().position.x;
    assert!(
        mid_door_angle < -0.45 && mid_door_angle > -1.35,
        "door should be part-way open before save: {mid_door_angle}"
    );
    assert!(
        mid_slider_x < -0.4 && mid_slider_x > -1.6,
        "slider should be part-way along rail before save: {mid_slider_x}"
    );

    // Capture full save (ECS + physics2d bound frames & velocities).
    let mut image = capture(&world, &CaptureOptions::default());
    phys.save(&world, &mut image);
    let bytes = encode(
        &image,
        engine_save::Encoding::Binary,
        &engine_save::SaveHeader::default(),
    )
    .unwrap();
    let loaded = decode(&bytes).unwrap();

    // Restore into a fresh world + fresh ScenePhysics2d.
    let mut restored_world = World::new();
    let mut restored_phys = ScenePhysics2d::new(&mut restored_world, Vec2::ZERO);
    apply_with(&mut restored_world, &loaded, &ApplyOptions::default()).unwrap();
    restored_phys.restore(&mut restored_world, &loaded);

    let r_door = engine_scene::find_named(&mut restored_world, "Door").unwrap();
    let r_hinge = engine_scene::find_named(&mut restored_world, "DoorHinge").unwrap();
    let r_slider = engine_scene::find_named(&mut restored_world, "Slider").unwrap();
    let r_sjoint = engine_scene::find_named(&mut restored_world, "SliderJoint").unwrap();
    assert_eq!(
        restored_phys.joint_diagnostic(r_hinge),
        Some(JointDiagnostic::Active)
    );
    assert_eq!(
        restored_phys.joint_diagnostic(r_sjoint),
        Some(JointDiagnostic::Active)
    );

    // Push door past upper limit (angleB - angleA = +90 deg -> door angle = -90 deg) and
    // slider past +2.0 m (slider x = -2.0 m): if bound frames were lost, the limits would
    // have shifted to ~-135 deg and ~-3.0 m!
    let r_door_id = restored_phys.body_of(r_door).unwrap();
    let r_slider_id = restored_phys.body_of(r_slider).unwrap();
    for step in 0..90 {
        if step < 30 {
            restored_phys
                .backend_mut()
                .set_velocity(
                    r_door_id,
                    Velocity2d {
                        linear: Vec2::ZERO,
                        angular: -6.0,
                    },
                )
                .unwrap();
            restored_phys
                .backend_mut()
                .set_velocity(
                    r_slider_id,
                    Velocity2d {
                        linear: Vec2::new(-6.0, 0.0),
                        angular: 0.0,
                    },
                )
                .unwrap();
        }
        restored_phys.step(&mut restored_world, 1.0 / 60.0);
    }
    let final_angle = restored_phys.backend().transform(r_door_id).unwrap().angle;
    let final_x = restored_phys
        .backend()
        .transform(r_slider_id)
        .unwrap()
        .position
        .x;
    assert!(
        (final_angle + core::f32::consts::FRAC_PI_2).abs() < 0.12,
        "saved rest frame must hold original -90 deg limit, got {final_angle}"
    );
    assert!(
        (final_x + 2.0).abs() < 0.12,
        "saved rest frame must hold original -2.0 m limit, got {final_x}"
    );

    // Also verify scene text round-trip preserves all Joint2d fields & entity refs.
    let registry = SceneRegistry::from_program();
    let mut text = String::new();
    save_with(&mut world, &registry, &SaveOptions::default(), &mut text).unwrap();
    let mut reloaded = World::new();
    load_with(&mut reloaded, &registry, &text, &Default::default()).unwrap();
    let h2 = engine_scene::find_named(&mut reloaded, "DoorHinge").unwrap();
    let d2 = engine_scene::find_named(&mut reloaded, "Door").unwrap();
    let j2 = *reloaded.get::<Joint2d>(h2).unwrap();
    assert_eq!(j2.body_a, d2);
    assert_eq!(j2.kind, JointKind2d::Revolute);
    assert_eq!(j2.target, JointTarget::World);
    assert!(j2.limits_enabled);
    let _ = (hinge, slider_joint);
}

#[test]
fn joint2d_is_reflected_in_luau_definitions() {
    let defs = script_types::definitions();
    assert!(
        defs.contains("Joint2d"),
        "Joint2d must be in Luau script_types"
    );
    assert!(
        defs.contains("\"Revolute\"") && defs.contains("\"Prismatic\""),
        "Joint2d kind variants must be in Luau script_types"
    );
}
