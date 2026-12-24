//! 2D joint tests on Box2D v3.2.0 (E14.3 Stage 2): Revolute, Distance, Weld, Prismatic,
//! world-anchored joints, collide_connected filtering, validation, 10k churn & determinism.

#![allow(clippy::unwrap_used)]

use engine_core::math::Vec2;
use engine_physics2d::{
    BodyKind, Joint2dDesc, Joint2dKind, Material, Physics2dError, Shape, Spring2d, Velocity2d,
    World2d,
};

fn add_box(
    w: &mut World2d,
    kind: BodyKind,
    pos: Vec2,
    hx: f32,
    hy: f32,
) -> engine_physics2d::BodyId {
    let b = w.create_body(kind, pos, 0.0);
    w.add_shape(
        b,
        Shape::Box {
            half_extents: Vec2::new(hx, hy),
        },
        Material::default(),
    )
    .unwrap();
    b
}

#[test]
fn revolute_pendulum_limits_and_spring() {
    let mut w = World2d::new(Vec2::new(0.0, -10.0));
    let bar = add_box(&mut w, BodyKind::Dynamic, Vec2::new(1.0, 4.0), 1.0, 0.1);
    let j = w
        .create_joint(&Joint2dDesc {
            body_a: bar,
            body_b: None,
            local_anchor_a: Vec2::new(-1.0, 0.0),
            local_angle_a: 0.0,
            local_anchor_b: Vec2::new(0.0, 4.0),
            local_angle_b: 0.0,
            collide_connected: false,
            kind: Joint2dKind::Revolute {
                limits: Some((-0.5, 0.5)),
                spring: Spring2d::default(),
            },
        })
        .unwrap();
    assert!(w.is_joint_valid(j));

    for _ in 0..120 {
        w.step(1.0 / 60.0, 4);
    }
    let t = w.transform(bar).unwrap();
    // Anchor at local (-1, 0) stays pinned at world (0, 4).
    let (s, c) = t.angle.sin_cos();
    let world_anchor = t.position + Vec2::new(-c, -s);
    assert!(
        world_anchor.distance(Vec2::new(0.0, 4.0)) < 0.03,
        "pivot drifted: {world_anchor:?}"
    );
    // Gravity swings clockwise (negative angle) and stops at lower limit -0.5 rad.
    assert!(
        t.angle < -0.35 && t.angle > -0.62,
        "hinge angle should rest at lower limit -0.5 rad: {}",
        t.angle
    );

    // Soft spring pulls back toward 0 rad when gravity is off.
    let mut w2 = World2d::new(Vec2::ZERO);
    let b2 = add_box(&mut w2, BodyKind::Dynamic, Vec2::ZERO, 0.5, 0.1);
    w2.create_joint(&Joint2dDesc {
        body_a: b2,
        body_b: None,
        local_anchor_a: Vec2::ZERO,
        local_angle_a: 0.0,
        local_anchor_b: Vec2::ZERO,
        local_angle_b: 0.0,
        collide_connected: false,
        kind: Joint2dKind::Revolute {
            limits: None,
            spring: Spring2d {
                hertz: 2.0,
                damping_ratio: 0.6,
            },
        },
    })
    .unwrap();
    w2.set_velocity(
        b2,
        Velocity2d {
            linear: Vec2::ZERO,
            angular: 10.0,
        },
    )
    .unwrap();
    let mut peak = 0.0_f32;
    for _ in 0..180 {
        w2.step(1.0 / 60.0, 4);
        peak = peak.max(w2.transform(b2).unwrap().angle.abs());
    }
    assert!(peak > 0.15, "bar should deflect: peak={peak}");
    let settled = w2.transform(b2).unwrap().angle;
    assert!(
        settled.abs() < 0.05,
        "damped spring should settle back near 0 rad: {settled}"
    );
}

#[test]
fn distance_rod_slack_rope_and_spring() {
    // 1. Rigid rod of length 2 m under gravity.
    let mut w = World2d::new(Vec2::new(0.0, -10.0));
    let bob = add_box(&mut w, BodyKind::Dynamic, Vec2::new(2.0, 5.0), 0.2, 0.2);
    w.create_joint(&Joint2dDesc {
        body_a: bob,
        body_b: None,
        local_anchor_a: Vec2::ZERO,
        local_angle_a: 0.0,
        local_anchor_b: Vec2::new(0.0, 5.0),
        local_angle_b: 0.0,
        collide_connected: false,
        kind: Joint2dKind::Distance {
            rest_length: 2.0,
            limits: None,
            spring: Spring2d::default(),
        },
    })
    .unwrap();
    for _ in 0..90 {
        w.step(1.0 / 60.0, 4);
        let d = w
            .transform(bob)
            .unwrap()
            .position
            .distance(Vec2::new(0.0, 5.0));
        assert!((d - 2.0).abs() < 0.05, "rigid rod distance drifted: {d}");
    }

    // 2. Slack rope [0.05, 2.0] with hertz=0: falls freely from y=4.5 until distance hits 2.0.
    let mut w_rope = World2d::new(Vec2::new(0.0, -10.0));
    let weight = add_box(
        &mut w_rope,
        BodyKind::Dynamic,
        Vec2::new(0.0, 4.5),
        0.2,
        0.2,
    );
    w_rope
        .create_joint(&Joint2dDesc {
            body_a: weight,
            body_b: None,
            local_anchor_a: Vec2::ZERO,
            local_angle_a: 0.0,
            local_anchor_b: Vec2::new(0.0, 5.0),
            local_angle_b: 0.0,
            collide_connected: false,
            kind: Joint2dKind::Distance {
                rest_length: 0.5,
                limits: Some((0.05, 2.0)),
                spring: Spring2d::default(),
            },
        })
        .unwrap();
    for _ in 0..120 {
        w_rope.step(1.0 / 60.0, 4);
    }
    let pos = w_rope.transform(weight).unwrap().position;
    let d = pos.distance(Vec2::new(0.0, 5.0));
    assert!(
        d > 1.85 && d < 2.15,
        "slack rope should hang at max limit 2.0 m: d={d}, pos={pos:?}"
    );
}

#[test]
fn weld_and_prismatic_piston() {
    // 1. Weld holds two stacked boxes together when the lower body is pushed.
    let mut w = World2d::new(Vec2::ZERO);
    let a = add_box(&mut w, BodyKind::Dynamic, Vec2::new(0.0, 0.0), 0.5, 0.5);
    let b = add_box(&mut w, BodyKind::Dynamic, Vec2::new(0.0, 1.0), 0.5, 0.5);
    w.create_joint(&Joint2dDesc {
        body_a: a,
        body_b: Some(b),
        local_anchor_a: Vec2::new(0.0, 0.5),
        local_angle_a: 0.0,
        local_anchor_b: Vec2::new(0.0, -0.5),
        local_angle_b: 0.0,
        collide_connected: false,
        kind: Joint2dKind::Weld {
            spring: Spring2d::default(),
        },
    })
    .unwrap();
    w.set_velocity(
        a,
        Velocity2d {
            linear: Vec2::new(4.0, 0.0),
            angular: 0.0,
        },
    )
    .unwrap();
    for _ in 0..60 {
        w.step(1.0 / 60.0, 4);
    }
    let ta = w.transform(a).unwrap();
    let tb = w.transform(b).unwrap();
    assert!(ta.position.x > 1.0 && tb.position.x > 1.0);
    assert!((tb.position.distance(ta.position) - 1.0).abs() < 0.05);

    // 2. Prismatic piston sliding along +X within [-1.0, 1.5] under gravity + horizontal push.
    let mut wp = World2d::new(Vec2::new(0.0, -10.0));
    let slider = add_box(&mut wp, BodyKind::Dynamic, Vec2::new(0.0, 3.0), 0.4, 0.4);
    wp.create_joint(&Joint2dDesc {
        body_a: slider,
        body_b: None,
        local_anchor_a: Vec2::ZERO,
        local_angle_a: 0.0,
        local_anchor_b: Vec2::new(0.0, 3.0),
        local_angle_b: 0.0,
        collide_connected: false,
        kind: Joint2dKind::Prismatic {
            limits: Some((-1.0, 1.5)),
            spring: Spring2d::default(),
        },
    })
    .unwrap();
    wp.set_velocity(
        slider,
        Velocity2d {
            linear: Vec2::new(12.0, 0.0),
            angular: 0.0,
        },
    )
    .unwrap();
    for _ in 0..90 {
        wp.step(1.0 / 60.0, 4);
    }
    let ts = wp.transform(slider).unwrap();
    // Stays on rail y=3, angle=0, clamped to upper limit.
    assert!(
        (ts.position.y - 3.0).abs() < 0.03,
        "slipped off rail: {ts:?}"
    );
    assert!(ts.angle.abs() < 0.03, "rotated on prismatic rail: {ts:?}");
    assert!(
        ts.position.x.abs() <= 1.56 && ts.position.x > 0.5,
        "clamped at prismatic stop: {ts:?}"
    );
}

#[test]
fn collide_connected_toggles_contact_between_linked_bodies() {
    let run = |collide_connected: bool| -> usize {
        let mut w = World2d::new(Vec2::ZERO);
        let a = add_box(&mut w, BodyKind::Dynamic, Vec2::new(0.0, 0.0), 0.5, 0.5);
        let b = add_box(&mut w, BodyKind::Dynamic, Vec2::new(0.2, 0.0), 0.5, 0.5);
        w.create_joint(&Joint2dDesc {
            body_a: a,
            body_b: Some(b),
            local_anchor_a: Vec2::ZERO,
            local_angle_a: 0.0,
            local_anchor_b: Vec2::ZERO,
            local_angle_b: 0.0,
            collide_connected,
            kind: Joint2dKind::Revolute {
                limits: None,
                spring: Spring2d::default(),
            },
        })
        .unwrap();
        let mut contacts = 0;
        for _ in 0..10 {
            w.step(1.0 / 60.0, 4);
            contacts += w.contact_begins().len();
        }
        contacts
    };
    assert_eq!(run(false), 0, "collide_connected=false suppresses contacts");
    assert!(run(true) > 0, "collide_connected=true allows contacts");
}

#[test]
fn validation_churn_10k_and_determinism() {
    let mut w = World2d::new(Vec2::new(0.0, -9.81));
    let a = add_box(&mut w, BodyKind::Dynamic, Vec2::ZERO, 0.5, 0.5);
    let b = add_box(&mut w, BodyKind::Dynamic, Vec2::new(2.0, 0.0), 0.5, 0.5);

    // Self-link rejected.
    assert_eq!(
        w.create_joint(&Joint2dDesc {
            body_a: a,
            body_b: Some(a),
            local_anchor_a: Vec2::ZERO,
            local_angle_a: 0.0,
            local_anchor_b: Vec2::ZERO,
            local_angle_b: 0.0,
            collide_connected: false,
            kind: Joint2dKind::Weld {
                spring: Spring2d::default(),
            },
        }),
        Err(Physics2dError::InvalidJoint)
    );
    // Inverted limits rejected.
    assert_eq!(
        w.create_joint(&Joint2dDesc {
            body_a: a,
            body_b: Some(b),
            local_anchor_a: Vec2::ZERO,
            local_angle_a: 0.0,
            local_anchor_b: Vec2::ZERO,
            local_angle_b: 0.0,
            collide_connected: false,
            kind: Joint2dKind::Revolute {
                limits: Some((1.0, -1.0)),
                spring: Spring2d::default(),
            },
        }),
        Err(Physics2dError::InvalidJoint)
    );

    // 10,000 create/destroy cycles: generational handles stay valid and stale handles fail.
    let mut prev = None;
    for _ in 0..10_000 {
        let j = w
            .create_joint(&Joint2dDesc {
                body_a: a,
                body_b: Some(b),
                local_anchor_a: Vec2::ZERO,
                local_angle_a: 0.0,
                local_anchor_b: Vec2::ZERO,
                local_angle_b: 0.0,
                collide_connected: false,
                kind: Joint2dKind::Revolute {
                    limits: None,
                    spring: Spring2d::default(),
                },
            })
            .unwrap();
        assert!(w.is_joint_valid(j));
        w.destroy_joint(j).unwrap();
        assert!(!w.is_joint_valid(j));
        assert_eq!(w.destroy_joint(j), Err(Physics2dError::InvalidJoint));
        if let Some(old) = prev {
            assert!(!w.is_joint_valid(old));
        }
        prev = Some(j);
    }

    // Destroying an attached body invalidates its joint cleanly.
    let j = w
        .create_joint(&Joint2dDesc {
            body_a: a,
            body_b: Some(b),
            local_anchor_a: Vec2::ZERO,
            local_angle_a: 0.0,
            local_anchor_b: Vec2::ZERO,
            local_angle_b: 0.0,
            collide_connected: false,
            kind: Joint2dKind::Weld {
                spring: Spring2d::default(),
            },
        })
        .unwrap();
    w.destroy_body(b).unwrap();
    assert!(!w.is_joint_valid(j));
    assert_eq!(w.destroy_joint(j), Err(Physics2dError::InvalidJoint));

    // Determinism: two identical 6-link chains produce bit-exact transforms after 180 steps.
    let run_chain = || -> Vec<[u32; 3]> {
        let mut cw = World2d::new(Vec2::new(0.0, -9.81));
        let mut prev_b = None;
        let mut ids = Vec::new();
        for i in 0..6 {
            let link = add_box(
                &mut cw,
                BodyKind::Dynamic,
                Vec2::new((i as f32 + 0.5) * 0.8, 6.0),
                0.35,
                0.1,
            );
            cw.create_joint(&Joint2dDesc {
                body_a: link,
                body_b: prev_b,
                local_anchor_a: Vec2::new(-0.4, 0.0),
                local_angle_a: 0.0,
                local_anchor_b: if prev_b.is_some() {
                    Vec2::new(0.4, 0.0)
                } else {
                    Vec2::new(0.0, 6.0)
                },
                local_angle_b: 0.0,
                collide_connected: false,
                kind: Joint2dKind::Revolute {
                    limits: None,
                    spring: Spring2d::default(),
                },
            })
            .unwrap();
            prev_b = Some(link);
            ids.push(link);
        }
        for _ in 0..180 {
            cw.step(1.0 / 60.0, 4);
        }
        ids.into_iter()
            .map(|id| {
                let t = cw.transform(id).unwrap();
                [
                    t.position.x.to_bits(),
                    t.position.y.to_bits(),
                    t.angle.to_bits(),
                ]
            })
            .collect()
    };
    assert_eq!(
        run_chain(),
        run_chain(),
        "2D joint chain must be deterministic"
    );
}
