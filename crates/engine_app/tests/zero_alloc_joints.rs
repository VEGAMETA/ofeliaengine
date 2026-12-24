//! Steady-state 3D joints (`Joint`, `ScenePhysics::sync_joints`) allocate nothing per
//! frame (CLAUDE.md §5, E14.3): tested both on a headless `ScenePhysics` (with and without
//! joints) and inside full `Player` frames on GPU. One test per file, so nothing else
//! allocates concurrently.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;
#[path = "common/counting.rs"]
mod counting;

use engine_app::{
    Body2d, Collider2d, Joint, Joint2d, Motion2d, ScenePhysics, ScenePhysics2d, Window,
};
use engine_core::math::{Affine3A, Quat, Vec2, Vec3};
use engine_ecs::{GlobalTransform, Transform, World};
use engine_physics::ecs::{PhysicsPose, RigidBody};
use engine_physics::{BodyDesc, PhysicsBackend, PhysicsSettings, ShapeDesc};

#[global_allocator]
static GLOBAL: counting::CountingAllocator = counting::CountingAllocator;

#[test]
fn steady_state_joints_do_not_allocate() {
    // 1. Headless ScenePhysics with 0 joints: zero allocations.
    {
        let mut world = World::new();
        let mut physics = ScenePhysics::new(&PhysicsSettings {
            threads: 0,
            ..PhysicsSettings::default()
        })
        .unwrap();
        // Warm up once.
        physics.sync_joints(&mut world).unwrap();
        let before = counting::allocations();
        for _ in 0..120 {
            physics.sync_joints(&mut world).unwrap();
        }
        let allocs = counting::allocations() - before;
        println!("120 sync_joints (no joints): {allocs} allocations");
        assert_eq!(allocs, 0, "sync_joints with no joints must not allocate");
    }

    // 1b. Headless ScenePhysics2d with 0 joints and with an active 6-link 2D jointed chain:
    // zero Rust heap allocations in steady state.
    {
        let mut world = World::new();
        let mut phys2d = ScenePhysics2d::new(&mut world, Vec2::new(0.0, -9.81));
        phys2d.step(&mut world, 1.0 / 60.0);
        let before = counting::allocations();
        for _ in 0..120 {
            phys2d.step(&mut world, 1.0 / 60.0);
        }
        let allocs = counting::allocations() - before;
        println!("120 ScenePhysics2d::step (no 2D joints): {allocs} allocations");
        assert_eq!(allocs, 0, "ScenePhysics2d without joints must not allocate");

        let mut links2d = Vec::new();
        for i in 0..6 {
            let e = world.spawn((
                Transform::from_xyz(0.3 + i as f32 * 0.6, 6.0, 0.0),
                Collider2d {
                    half_extents: Vec2::new(0.25, 0.08),
                    ..Collider2d::default()
                },
                Body2d {
                    motion: Motion2d::Dynamic,
                },
            ));
            links2d.push(e);
        }
        world.spawn((Joint2d {
            anchor_a: Vec2::new(-0.3, 0.0),
            ..Joint2d::revolute_to_world(links2d[0])
        },));
        for i in 1..links2d.len() {
            world.spawn((Joint2d {
                anchor_a: Vec2::new(-0.3, 0.0),
                ..Joint2d::revolute(links2d[i], links2d[i - 1])
            },));
        }
        // Warm up 10 steps so Box2D & sync buffers settle.
        for _ in 0..10 {
            phys2d.step(&mut world, 1.0 / 60.0);
        }
        assert_eq!(phys2d.active_joint_count(), 6);
        let before = counting::allocations();
        for _ in 0..120 {
            phys2d.step(&mut world, 1.0 / 60.0);
        }
        let allocs = counting::allocations() - before;
        println!("120 ScenePhysics2d::step (6 active 2D joints): {allocs} allocations");
        assert_eq!(
            allocs, 0,
            "ScenePhysics2d with active joints must not allocate"
        );
    }

    // 2. Full Player frames with own_physics enabled and an active 8-link jointed chain:
    // zero Rust heap allocations per frame in steady state.
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 64,
            height: 64,
        };
        settings.physics = Some(PhysicsSettings {
            threads: 0,
            ..PhysicsSettings::default()
        });
    }) else {
        return;
    };

    let mut links = Vec::new();
    let shape = player
        .physics_mut()
        .unwrap()
        .physics()
        .create_shape(&ShapeDesc::Box {
            half_extents: Vec3::new(0.3, 0.1, 0.1),
        })
        .unwrap();
    for i in 0..8 {
        let pos = Vec3::new(0.3 + i as f32 * 0.6, 8.0, 0.0);
        let body = player
            .physics_mut()
            .unwrap()
            .physics()
            .create_body(&BodyDesc {
                allow_sleeping: false,
                ..BodyDesc::dynamic(shape, pos)
            })
            .unwrap();
        let e = player.world_mut().spawn((
            RigidBody::new(body),
            PhysicsPose::at(pos, Quat::IDENTITY),
            Transform::from_translation(pos),
            GlobalTransform(Affine3A::from_translation(pos)),
        ));
        links.push(e);
    }
    player
        .world_mut()
        .spawn((Joint::point_to_world(links[0], Vec3::new(-0.3, 0.0, 0.0)),));
    for i in 1..links.len() {
        player.world_mut().spawn((Joint::point(
            links[i],
            links[i - 1],
            Vec3::new(-0.3, 0.0, 0.0),
        ),));
    }

    counting::assert_steady_state(&mut player, &mut game);
    assert_eq!(player.physics().unwrap().active_joints(), 8);
}
