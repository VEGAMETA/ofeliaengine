//! Constraint coverage (E14.3 Stage 1): fixed, point, hinge, distance, slider, soft
//! springs, local-space frames with non-zero COM offset, connected-component collision
//! filtering (GroupFilterTable vs EngineSparsePairFilter), refcounted multi-joint pairs,
//! generational slot reuse over 10,000 cycles, determinism and zero steady-state allocs.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use core::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};
use engine_core::math::{Quat, Vec3};
use engine_physics::{
    BodyDesc, CompoundChild, ConstraintDesc, ConstraintKind, ConstraintSpace, ContactKind,
    MotionType, PhysicsBackend, PhysicsError, PhysicsSettings, ShapeDesc, SpringSettings,
};
use engine_physics_jolt::JoltBackend;

const DT: f32 = 1.0 / 60.0;

fn deterministic_world() -> JoltBackend {
    JoltBackend::new(&PhysicsSettings {
        threads: 0,
        ..PhysicsSettings::default()
    })
    .unwrap()
}

fn step_n(w: &mut JoltBackend, n: u32) {
    for _ in 0..n {
        w.step(DT, 1).unwrap();
    }
}

#[test]
fn pendulum_preserves_radius_and_swings() {
    let mut w = deterministic_world();
    let ball = w.create_shape(&ShapeDesc::Sphere { radius: 0.25 }).unwrap();
    let bob = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            ..BodyDesc::dynamic(ball, Vec3::new(2.0, 5.0, 0.0))
        })
        .unwrap();
    let pivot = Vec3::new(0.0, 5.0, 0.0);
    w.create_constraint(&ConstraintDesc::point_world(bob, None, pivot))
        .unwrap();

    step_n(&mut w, 90);
    let (pos, _) = w.transform(bob).unwrap();
    let radius = (pos - pivot).length();
    assert!(
        (radius - 2.0).abs() < 0.03,
        "pendulum radius drifted: {radius}"
    );
    assert!(pos.y < 5.0, "pendulum should swing below pivot: {pos}");
}

#[test]
fn door_hinge_hard_and_soft_limits() {
    let mut w = deterministic_world();
    w.set_gravity(Vec3::ZERO);
    let door_shape = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::new(0.5, 1.0, 0.05),
        })
        .unwrap();
    let door = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            linear_damping: 0.0,
            angular_damping: 0.0,
            ..BodyDesc::dynamic(door_shape, Vec3::new(0.5, 1.0, 0.0))
        })
        .unwrap();
    // Hard hinge on +Y at origin with limits [0, +pi/2].
    w.create_constraint(&ConstraintDesc::hinge_world(
        door,
        None,
        Vec3::new(0.0, 1.0, 0.0),
        Vec3::Y,
        Some((0.0, FRAC_PI_2)),
    ))
    .unwrap();
    // Push door toward +pi/2 in Jolt's hinge convention (body2 relative to body1:
    // rotating body1 by -Y increases Jolt theta toward +pi/2).
    w.set_velocity(door, Vec3::ZERO, Vec3::new(0.0, -8.0, 0.0));
    step_n(&mut w, 60);
    let (_, rot) = w.transform(door).unwrap();
    let x_dir = rot * Vec3::X;
    let body1_angle = (-x_dir.z).atan2(x_dir.x);
    let jolt_theta = -body1_angle;
    assert!(
        (-0.05..=FRAC_PI_2 + 0.05).contains(&jolt_theta),
        "hard hinge angle {jolt_theta} exceeded [0, pi/2]"
    );
    assert!(
        jolt_theta > FRAC_PI_2 - 0.15,
        "hard hinge should reach upper limit +pi/2, got {jolt_theta}"
    );

    // Soft hinge spring should yield beyond limit briefly under strong torque, then spring back.
    let mut w_soft = deterministic_world();
    w_soft.set_gravity(Vec3::ZERO);
    let s_shape = w_soft
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::new(0.5, 1.0, 0.05),
        })
        .unwrap();
    let s_door = w_soft
        .create_body(&BodyDesc {
            allow_sleeping: false,
            angular_damping: 0.1,
            ..BodyDesc::dynamic(s_shape, Vec3::new(0.5, 1.0, 0.0))
        })
        .unwrap();
    w_soft
        .create_constraint(
            &ConstraintDesc::hinge_world(
                s_door,
                None,
                Vec3::new(0.0, 1.0, 0.0),
                Vec3::Y,
                Some((-FRAC_PI_4, FRAC_PI_4)),
            )
            .with_spring(SpringSettings::new(2.0, 0.5)),
        )
        .unwrap();
    w_soft.set_velocity(s_door, Vec3::ZERO, Vec3::new(0.0, -12.0, 0.0));
    let mut max_overshoot = 0.0f32;
    for _ in 0..120 {
        w_soft.step(DT, 1).unwrap();
        let (_, r) = w_soft.transform(s_door).unwrap();
        let d = r * Vec3::X;
        let theta = -((-d.z).atan2(d.x));
        max_overshoot = max_overshoot.max(theta);
    }
    let (_, final_r) = w_soft.transform(s_door).unwrap();
    let final_d = final_r * Vec3::X;
    let final_angle = -((-final_d.z).atan2(final_d.x));
    assert!(
        max_overshoot > FRAC_PI_4 + 0.05,
        "soft hinge should overshoot past limit under impulse: max={max_overshoot}"
    );
    assert!(
        final_angle < max_overshoot - 0.05,
        "soft hinge spring should pull back: max={max_overshoot}, final={final_angle}"
    );
}

#[test]
fn hinge_asymmetric_positive_limits_work() {
    let mut w = deterministic_world();
    w.set_gravity(Vec3::ZERO);
    let shape = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::new(0.5, 0.2, 0.1),
        })
        .unwrap();
    let body = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            angular_damping: 2.0,
            ..BodyDesc::dynamic(shape, Vec3::new(0.5, 0.0, 0.0))
        })
        .unwrap();
    // Positive-only limit [0.5, 1.0] rad (excludes 0): Jolt requires min <= 0 <= max, so
    // the backend shifts the reference normal internally.
    let (min_lim, max_lim) = (0.5f32, 1.0f32);
    w.create_constraint(&ConstraintDesc::hinge_world(
        body,
        None,
        Vec3::ZERO,
        Vec3::Y,
        Some((min_lim, max_lim)),
    ))
    .unwrap();
    step_n(&mut w, 120);
    let (_, rot) = w.transform(body).unwrap();
    let dir = rot * Vec3::X;
    // Check signed angle of body (body1) relative to world (body2).
    // Note Jolt measures angle of body2 relative to body1: q2 * r0^-1 * q1^-1.
    // With body2 = world (I), body1 rotated by -theta has Jolt theta = +theta.
    let body1_angle = (-dir.z).atan2(dir.x);
    let jolt_theta = -body1_angle;
    assert!(
        (min_lim - 0.08..=max_lim + 0.08).contains(&jolt_theta),
        "asymmetric hinge settled at jolt_theta={jolt_theta}, expected in [{min_lim}, {max_lim}]"
    );
}

#[test]
fn piston_slider_limits_and_asymmetric_range() {
    let mut w = deterministic_world();
    w.set_gravity(Vec3::new(0.0, -9.81, 0.0));
    let shape = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.25),
        })
        .unwrap();
    let frame = w
        .create_body(&BodyDesc::fixed(shape, Vec3::new(0.0, 5.0, 0.0)))
        .unwrap();
    let piston = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            ..BodyDesc::dynamic(shape, Vec3::new(0.0, 5.0, 0.0))
        })
        .unwrap();
    // Slide along +Y with limits [-1.5, 0.5] (piston falls down to y = 5 - 1.5 = 3.5).
    w.create_constraint(&ConstraintDesc::slider_world(
        frame,
        Some(piston),
        Vec3::new(0.0, 5.0, 0.0),
        Vec3::Y,
        Some((-1.5, 0.5)),
    ))
    .unwrap();
    step_n(&mut w, 120);
    let (pos, rot) = w.transform(piston).unwrap();
    assert!(
        pos.x.abs() < 0.02 && pos.z.abs() < 0.02,
        "slider left axis: {pos}"
    );
    assert!(
        (pos.y - 3.5).abs() < 0.05,
        "piston should stop at lower limit y=3.5, got {pos}"
    );
    assert!(
        rot.angle_between(Quat::IDENTITY) < 0.02,
        "slider should lock rotation"
    );

    // Positive-only range [+0.5, +1.5] along +Y pulls piston UP into [5.5, 6.5].
    let mut w2 = deterministic_world();
    w2.set_gravity(Vec3::ZERO);
    let s2 = w2
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.25),
        })
        .unwrap();
    let f2 = w2
        .create_body(&BodyDesc::fixed(s2, Vec3::new(0.0, 5.0, 0.0)))
        .unwrap();
    let p2 = w2
        .create_body(&BodyDesc {
            allow_sleeping: false,
            linear_damping: 2.0,
            ..BodyDesc::dynamic(s2, Vec3::new(0.0, 5.0, 0.0))
        })
        .unwrap();
    w2.create_constraint(&ConstraintDesc::slider_world(
        f2,
        Some(p2),
        Vec3::new(0.0, 5.0, 0.0),
        Vec3::Y,
        Some((0.5, 1.5)),
    ))
    .unwrap();
    step_n(&mut w2, 90);
    let (pos2, _) = w2.transform(p2).unwrap();
    assert!(
        (5.45..=6.55).contains(&pos2.y),
        "asymmetric slider should move into [5.5, 6.5], got {pos2}"
    );
}

#[test]
fn rope_and_rod_distance_constraints() {
    let mut w = deterministic_world();
    let ball = w.create_shape(&ShapeDesc::Sphere { radius: 0.2 }).unwrap();
    // Rope: min=0, max=2.0 from anchor (0, 5, 0). Starts at (0, 5, 0) and falls to y=3.0.
    let rope_bob = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            ..BodyDesc::dynamic(ball, Vec3::new(0.0, 5.0, 0.0))
        })
        .unwrap();
    w.create_constraint(&ConstraintDesc::distance_world(
        rope_bob,
        None,
        Vec3::new(0.0, 5.0, 0.0),
        Vec3::new(0.0, 5.0, 0.0),
        0.0,
        2.0,
    ))
    .unwrap();

    // Auto-length rod: min=-1, max=-1 uses initial separation (3.0 m).
    let rod_bob = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            ..BodyDesc::dynamic(ball, Vec3::new(8.0, 5.0, 0.0))
        })
        .unwrap();
    let rod_anchor = Vec3::new(5.0, 5.0, 0.0);
    w.create_constraint(&ConstraintDesc::distance_world(
        rod_bob,
        None,
        Vec3::new(8.0, 5.0, 0.0),
        rod_anchor,
        -1.0,
        -1.0,
    ))
    .unwrap();

    step_n(&mut w, 120);
    let (rope_pos, _) = w.transform(rope_bob).unwrap();
    assert!(
        (rope_pos - Vec3::new(0.0, 5.0, 0.0)).length() <= 2.06,
        "rope stretched beyond 2.0 m: {rope_pos}"
    );
    assert!(rope_pos.y < 3.5, "rope bob should have fallen: {rope_pos}");

    let (rod_pos, _) = w.transform(rod_bob).unwrap();
    let rod_len = (rod_pos - rod_anchor).length();
    assert!(
        (rod_len - 3.0).abs() < 0.04,
        "auto-length rod drifted from 3.0 m: {rod_len}"
    );
}

#[test]
fn closed_loop_and_partial_break_keep_collision_filtering_intact() {
    let mut w = deterministic_world();
    w.set_gravity(Vec3::ZERO);
    let box_shape = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.5),
        })
        .unwrap();
    // 4 overlapping dynamic boxes arranged in a closed loop 0-1-2-3-0.
    // All four start at the exact same position so any enabled pair immediately collides.
    let mut bodies = Vec::new();
    for _ in 0..4 {
        bodies.push(
            w.create_body(&BodyDesc {
                allow_sleeping: false,
                ..BodyDesc::dynamic(box_shape, Vec3::ZERO)
            })
            .unwrap(),
        );
    }
    let c01 = w
        .create_constraint(&ConstraintDesc::point_world(
            bodies[0],
            Some(bodies[1]),
            Vec3::ZERO,
        ))
        .unwrap();
    let _c12 = w
        .create_constraint(&ConstraintDesc::point_world(
            bodies[1],
            Some(bodies[2]),
            Vec3::ZERO,
        ))
        .unwrap();
    let _c23 = w
        .create_constraint(&ConstraintDesc::point_world(
            bodies[2],
            Some(bodies[3]),
            Vec3::ZERO,
        ))
        .unwrap();
    let _c30 = w
        .create_constraint(&ConstraintDesc::point_world(
            bodies[3],
            Some(bodies[0]),
            Vec3::ZERO,
        ))
        .unwrap();

    // Adjacent pairs (0,1), (1,2), (2,3), (3,0) must NOT collide; diagonals (0,2) and (1,3)
    // MUST still collide!
    w.step(DT, 1).unwrap();
    let has_pair = |events: &[engine_physics::ContactEvent], u: usize, v: usize| {
        let (a, b) = (bodies[u].min(bodies[v]), bodies[u].max(bodies[v]));
        events
            .iter()
            .any(|e| e.kind == ContactKind::Begin && e.a == a && e.b == b)
    };
    let ev = w.contact_events();
    assert!(
        !has_pair(ev, 0, 1),
        "disabled edge (0,1) should not collide"
    );
    assert!(
        !has_pair(ev, 1, 2),
        "disabled edge (1,2) should not collide"
    );
    assert!(
        !has_pair(ev, 2, 3),
        "disabled edge (2,3) should not collide"
    );
    assert!(
        !has_pair(ev, 3, 0),
        "disabled edge (3,0) should not collide"
    );
    assert!(
        has_pair(ev, 0, 2) || has_pair(ev, 1, 3),
        "non-adjacent diagonal bodies in same component must still collide"
    );

    // Break edge (0,1): 0 and 1 are STILL in the same connected component (0-3-2-1),
    // so (1,2), (2,3), (3,0) remain disabled, while (0,1) now collides!
    w.destroy_constraint(c01);
    for &b in &bodies {
        w.set_transform(b, Vec3::ZERO, Quat::IDENTITY);
        w.set_velocity(b, Vec3::ZERO, Vec3::ZERO);
    }
    w.step(DT, 1).unwrap();
    let ev2 = w.contact_events();
    assert!(
        has_pair(ev2, 0, 1),
        "re-enabled pair (0,1) should collide after destroying c01"
    );
    assert!(!has_pair(ev2, 1, 2), "(1,2) must stay disabled");
    assert!(!has_pair(ev2, 2, 3), "(2,3) must stay disabled");
    assert!(!has_pair(ev2, 3, 0), "(3,0) must stay disabled");
}

#[test]
fn multi_joint_refcount_and_contact_cache_invalidation() {
    let mut w = deterministic_world();
    w.set_gravity(Vec3::ZERO);
    let shape = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.5),
        })
        .unwrap();
    let a = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::new(0.0, 0.0, 0.0)))
        .unwrap();
    let b = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::new(0.4, 0.0, 0.0)))
        .unwrap();

    // Initially overlapping -> Begin contact event.
    w.step(DT, 1).unwrap();
    assert!(
        w.contact_events()
            .iter()
            .any(|e| e.kind == ContactKind::Begin),
        "overlapping unlinked bodies must collide"
    );

    // Move back to overlapping and add TWO constraints with collide_connected = false.
    w.set_transform(a, Vec3::ZERO, Quat::IDENTITY);
    w.set_transform(b, Vec3::new(0.4, 0.0, 0.0), Quat::IDENTITY);
    w.set_velocity(a, Vec3::ZERO, Vec3::ZERO);
    w.set_velocity(b, Vec3::ZERO, Vec3::ZERO);
    let c1 = w
        .create_constraint(&ConstraintDesc::distance_world(
            a,
            Some(b),
            Vec3::ZERO,
            Vec3::new(0.4, 0.0, 0.0),
            0.0,
            5.0,
        ))
        .unwrap();
    let c2 = w
        .create_constraint(&ConstraintDesc::distance_world(
            a,
            Some(b),
            Vec3::ZERO,
            Vec3::new(0.4, 0.0, 0.0),
            0.0,
            5.0,
        ))
        .unwrap();
    // Contact cache must be invalidated: no new Begin contact and bodies do not get pushed apart.
    step_n(&mut w, 10);
    let (pa, _) = w.transform(a).unwrap();
    let (pb, _) = w.transform(b).unwrap();
    assert!(
        (pb.x - pa.x - 0.4).abs() < 0.05,
        "disabled pair should stay overlapping: pa={pa}, pb={pb}"
    );

    // Destroy 1 of 2 constraints: refcount drops 2 -> 1, collision MUST stay disabled!
    w.destroy_constraint(c1);
    step_n(&mut w, 10);
    let (pa2, _) = w.transform(a).unwrap();
    let (pb2, _) = w.transform(b).unwrap();
    assert!(
        (pb2.x - pa2.x - 0.4).abs() < 0.05,
        "destroying 1 of 2 joints must keep collision disabled: pa={pa2}, pb={pb2}"
    );

    // Let them go to sleep (if allowed), then destroy the 2nd constraint:
    // collision re-enables, contact cache invalidates, bodies wake and push apart!
    w.destroy_constraint(c2);
    assert!(
        w.is_active(a) && w.is_active(b),
        "bodies must wake on filter change"
    );
    step_n(&mut w, 15);
    let (pa3, _) = w.transform(a).unwrap();
    let (pb3, _) = w.transform(b).unwrap();
    assert!(
        (pb3.x - pa3.x) > 0.85,
        "bodies must separate after last disabling joint is removed: pa={pa3}, pb={pb3}"
    );
}

#[test]
fn collide_connected_true_keeps_collision_enabled() {
    let mut w = deterministic_world();
    w.set_gravity(Vec3::ZERO);
    let shape = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.5),
        })
        .unwrap();
    let a = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::ZERO))
        .unwrap();
    let b = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::new(0.4, 0.0, 0.0)))
        .unwrap();
    w.create_constraint(
        &ConstraintDesc::distance_world(a, Some(b), Vec3::ZERO, Vec3::new(0.4, 0.0, 0.0), 0.0, 5.0)
            .with_collide_connected(true),
    )
    .unwrap();
    assert_eq!(w.collision_filter_bytes(), 0);
    w.step(DT, 1).unwrap();
    assert!(
        w.contact_events()
            .iter()
            .any(|e| e.kind == ContactKind::Begin),
        "collide_connected = true must allow collision"
    );
}

#[test]
fn local_space_respects_nonzero_com_offset_and_saved_pose() {
    let mut w = deterministic_world();
    // Compound shape whose single child box sits at local (0, -2, 0), so COM is at (0, -2, 0)
    // while body origin is at (0, 0, 0).
    let child_box = w
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::splat(0.25),
        })
        .unwrap();
    let offset_compound = w
        .create_shape(&ShapeDesc::Compound {
            children: &[CompoundChild {
                shape: child_box,
                position: Vec3::new(0.0, -2.0, 0.0),
                rotation: Quat::IDENTITY,
            }],
        })
        .unwrap();
    let bob = w
        .create_body(&BodyDesc {
            allow_sleeping: false,
            rotation: Quat::from_rotation_z(FRAC_PI_2),
            ..BodyDesc::dynamic(offset_compound, Vec3::new(0.0, 5.0, 0.0))
        })
        .unwrap();
    // Attach body-origin (0, 0, 0) in Local space to world (0, 5, 0). Because the backend
    // subtracts the COM offset (0, -2, 0), the body pivots around its origin (0, 5, 0)
    // and its COM swings down 2 m below (0, 5, 0), while its origin stays pinned at (0, 5, 0)!
    w.create_constraint(&ConstraintDesc {
        a: bob,
        b: None,
        collide_connected: false,
        space: ConstraintSpace::Local,
        kind: ConstraintKind::Point {
            anchor_a: Vec3::ZERO,
            anchor_b: Vec3::new(0.0, 5.0, 0.0),
        },
    })
    .unwrap();
    step_n(&mut w, 90);
    let (origin_pos, _) = w.transform(bob).unwrap();
    assert!(
        (origin_pos - Vec3::new(0.0, 5.0, 0.0)).length() < 0.03,
        "local anchor at body origin must stay pinned despite non-zero COM offset: {origin_pos}"
    );

    // Local-space Hinge created when body is ALREADY rotated by +45 deg around Y, with
    // limits [-pi/6, +pi/3] relative to the 0-deg rest frame (X axis aligned with world X).
    // Pushing it toward +Y must stop at +pi/3 (+60 deg), NOT at 45+60 = 105 deg!
    let mut w2 = deterministic_world();
    w2.set_gravity(Vec3::ZERO);
    let door_shape = w2
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::new(0.5, 1.0, 0.05),
        })
        .unwrap();
    let initial_rot = Quat::from_rotation_y(-FRAC_PI_4); // Jolt theta = +45 deg
    let door = w2
        .create_body(&BodyDesc {
            allow_sleeping: false,
            rotation: initial_rot,
            ..BodyDesc::dynamic(door_shape, initial_rot * Vec3::new(0.5, 0.0, 0.0))
        })
        .unwrap();
    w2.create_constraint(&ConstraintDesc {
        a: door,
        b: None,
        collide_connected: false,
        space: ConstraintSpace::Local,
        kind: ConstraintKind::Hinge {
            anchor_a: Vec3::new(-0.5, 0.0, 0.0),
            anchor_b: Vec3::ZERO,
            axis_a: Vec3::Y,
            normal_a: Vec3::X,
            axis_b: Vec3::Y,
            normal_b: Vec3::X,
            limits: Some((-PI / 6.0, PI / 3.0)),
            spring: SpringSettings::HARD,
        },
    })
    .unwrap();
    // Spin further in the -Y direction (increasing Jolt theta toward +pi/3).
    w2.set_velocity(door, Vec3::ZERO, Vec3::new(0.0, -6.0, 0.0));
    step_n(&mut w2, 60);
    let (_, rot) = w2.transform(door).unwrap();
    let dir = rot * Vec3::X;
    let body_angle = (-dir.z).atan2(dir.x);
    let jolt_theta = -body_angle;
    assert!(
        (jolt_theta - PI / 3.0).abs() < 0.08,
        "local hinge recreated at 45 deg must stop at +60 deg rest limit, got {jolt_theta} rad"
    );
}

#[test]
fn large_sparse_graph_matches_table_and_saves_memory() {
    const N: u32 = 256;

    let build_and_step = |threshold: usize| -> (u64, usize) {
        let mut w = deterministic_world();
        w.set_sparse_filter_threshold(threshold);
        let shape = w
            .create_shape(&ShapeDesc::Capsule {
                half_height: 0.3,
                radius: 0.1,
            })
            .unwrap();
        let mut prev = None;
        for i in 0..N {
            let center = Vec3::new(0.4 + i as f32 * 0.8, 300.0, 0.0);
            let body = w
                .create_body(&BodyDesc {
                    rotation: Quat::from_rotation_z(FRAC_PI_2),
                    allow_sleeping: false,
                    ..BodyDesc::dynamic(shape, center)
                })
                .unwrap();
            w.create_constraint(&ConstraintDesc::point_world(
                body,
                prev,
                Vec3::new(i as f32 * 0.8, 300.0, 0.0),
            ))
            .unwrap();
            prev = Some(body);
        }
        let bytes = w.collision_filter_bytes();
        step_n(&mut w, 15);
        (w.state_hash(), bytes)
    };

    let (hash_table, bytes_table) = build_and_step(usize::MAX);
    let (hash_sparse, bytes_sparse) = build_and_step(JoltBackend::SPARSE_FILTER_THRESHOLD);
    assert_eq!(
        hash_table, hash_sparse,
        "EngineSparsePairFilter must produce bit-identical simulation to GroupFilterTable"
    );
    assert!(
        bytes_sparse < bytes_table,
        "sparse filter ({bytes_sparse} B) must use less memory than GroupFilterTable ({bytes_table} B) on {N}-body chain"
    );
    println!(
        "256-body chain collision filter bytes: GroupFilterTable={bytes_table} B, EngineSparsePairFilter={bytes_sparse} B"
    );
}

#[test]
fn ten_thousand_constraint_cycles_bound_memory_and_reject_stale_ids() {
    let mut w = deterministic_world();
    let shape = w.create_shape(&ShapeDesc::Sphere { radius: 0.3 }).unwrap();
    let a = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::new(0.0, 2.0, 0.0)))
        .unwrap();
    let b = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::new(1.0, 2.0, 0.0)))
        .unwrap();
    let desc = ConstraintDesc::point_world(a, Some(b), Vec3::new(0.5, 2.0, 0.0));

    let first_id = w.create_constraint(&desc).unwrap();
    w.destroy_constraint(first_id);
    // Re-create reuses slot 0 with a new generation.
    let second_id = w.create_constraint(&desc).unwrap();
    assert_ne!(first_id, second_id, "reused slot must bump generation");
    // Destroying stale `first_id` must NOT destroy `second_id`!
    w.destroy_constraint(first_id);
    assert_eq!(w.live_constraints(), 1);
    w.destroy_constraint(second_id);
    assert_eq!(w.live_constraints(), 0);

    for _ in 0..10_000 {
        let id = w.create_constraint(&desc).unwrap();
        w.destroy_constraint(id);
    }
    assert_eq!(w.live_constraints(), 0);
    assert!(
        w.constraint_slot_capacity() <= 2,
        "constraint slot vec leaked: capacity={}",
        w.constraint_slot_capacity()
    );
    assert_eq!(
        w.collision_filter_bytes(),
        0,
        "collision filters must be released once all constraints are gone"
    );
}

#[test]
fn invalid_constraints_are_rejected() {
    let mut w = deterministic_world();
    let shape = w.create_shape(&ShapeDesc::Sphere { radius: 0.3 }).unwrap();
    let a = w
        .create_body(&BodyDesc::dynamic(shape, Vec3::ZERO))
        .unwrap();
    let b = w.create_body(&BodyDesc::dynamic(shape, Vec3::X)).unwrap();

    // Self-constraint.
    assert!(matches!(
        w.create_constraint(&ConstraintDesc::fixed_world(a, Some(a))),
        Err(PhysicsError::InvalidConstraint(_))
    ));
    // Degenerate zero axis.
    assert!(matches!(
        w.create_constraint(&ConstraintDesc::hinge_world(
            a,
            Some(b),
            Vec3::ZERO,
            Vec3::ZERO,
            None,
        )),
        Err(PhysicsError::InvalidConstraint(_))
    ));
    // Inverted hinge limits.
    assert!(matches!(
        w.create_constraint(&ConstraintDesc::hinge_world(
            a,
            Some(b),
            Vec3::ZERO,
            Vec3::Y,
            Some((1.0, -1.0)),
        )),
        Err(PhysicsError::InvalidConstraint(_))
    ));
    // Negative spring frequency.
    assert!(matches!(
        w.create_constraint(
            &ConstraintDesc::slider_world(a, Some(b), Vec3::ZERO, Vec3::X, Some((-1.0, 1.0)))
                .with_spring(SpringSettings::new(-2.0, 0.5)),
        ),
        Err(PhysicsError::InvalidConstraint(_))
    ));
    // NaN anchor.
    assert!(matches!(
        w.create_constraint(&ConstraintDesc::point_world(
            a,
            Some(b),
            Vec3::new(f32::NAN, 0.0, 0.0),
        )),
        Err(PhysicsError::InvalidConstraint(_))
    ));
    // Parallel normal in Local frame.
    assert!(matches!(
        w.create_constraint(&ConstraintDesc {
            a,
            b: Some(b),
            collide_connected: false,
            space: ConstraintSpace::Local,
            kind: ConstraintKind::Hinge {
                anchor_a: Vec3::ZERO,
                anchor_b: Vec3::ZERO,
                axis_a: Vec3::Y,
                normal_a: Vec3::Y,
                axis_b: Vec3::Y,
                normal_b: Vec3::X,
                limits: None,
                spring: SpringSettings::HARD,
            },
        }),
        Err(PhysicsError::InvalidConstraint(_))
    ));
    assert_eq!(w.live_constraints(), 0);
}

#[test]
fn constraints_are_deterministic() {
    let run = || {
        let mut w = deterministic_world();
        let box_s = w
            .create_shape(&ShapeDesc::Box {
                half_extents: Vec3::splat(0.3),
            })
            .unwrap();
        let a = w
            .create_body(&BodyDesc {
                motion: MotionType::Static,
                ..BodyDesc::fixed(box_s, Vec3::new(0.0, 5.0, 0.0))
            })
            .unwrap();
        let b = w
            .create_body(&BodyDesc {
                allow_sleeping: false,
                ..BodyDesc::dynamic(box_s, Vec3::new(1.0, 5.0, 0.0))
            })
            .unwrap();
        let c = w
            .create_body(&BodyDesc {
                allow_sleeping: false,
                ..BodyDesc::dynamic(box_s, Vec3::new(2.0, 5.0, 0.0))
            })
            .unwrap();
        w.create_constraint(
            &ConstraintDesc::hinge_world(
                a,
                Some(b),
                Vec3::new(0.5, 5.0, 0.0),
                Vec3::Z,
                Some((-1.0, 1.0)),
            )
            .with_spring(SpringSettings::new(4.0, 0.5)),
        )
        .unwrap();
        w.create_constraint(&ConstraintDesc::distance_world(
            b,
            Some(c),
            Vec3::new(1.0, 5.0, 0.0),
            Vec3::new(2.0, 5.0, 0.0),
            0.5,
            1.5,
        ))
        .unwrap();
        step_n(&mut w, 60);
        w.state_hash()
    };

    assert_eq!(
        run(),
        run(),
        "constrained simulation must be bit-exact deterministic"
    );
}
