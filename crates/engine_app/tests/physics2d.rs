//! A 2D scene collider reaches the player's fixed tick (ADR 0125, E13-5).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;
#[path = "common/counting.rs"]
mod counting;

use engine_app::{Body2d, Collider2d, SensorEvents2d, Window};
use engine_core::math::Vec2;
use engine_ecs::Transform;

#[global_allocator]
static GLOBAL: counting::CountingAllocator = counting::CountingAllocator;

#[test]
fn player_steps_2d_scene_bodies_and_releases_the_world_at_stop() {
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.tick_hz = 60.0;
        settings.window = Window::Offscreen {
            width: 96,
            height: 96,
        };
    }) else {
        return;
    };
    player.world_mut().spawn((
        Transform::from_xyz(0.0, -0.5, 0.0),
        Collider2d {
            half_extents: Vec2::new(10.0, 0.5),
            ..Collider2d::default()
        },
    ));
    let sensor = player.world_mut().spawn((
        Transform::from_xyz(0.0, -0.5, 0.0),
        Collider2d {
            offset: Vec2::Y,
            half_extents: Vec2::splat(0.25),
            sensor: true,
            ..Collider2d::default()
        },
    ));
    let entity = player.world_mut().spawn((
        Transform::from_xyz(0.0, 3.0, 1.0),
        Body2d::default(),
        Collider2d::default(),
    ));
    player.set_frame_time(Some(1.0 / 60.0));
    for _ in 0..90 {
        player.frame(&mut game).unwrap();
    }
    let at = player.world().get::<Transform>(entity).unwrap().translation;
    assert!((at.y - 0.5).abs() < 0.03, "{at:?}");
    assert_eq!(at.z, 1.0);
    let body = player.physics2d().unwrap().body_of(entity).unwrap();
    assert!(player.world().resource::<SensorEvents2d>().is_some());
    player.end_run();
    assert!(player.physics2d().is_none());
    assert!(player.world().resource::<SensorEvents2d>().is_none());
    player.frame(&mut game).unwrap();
    let next = player.physics2d().unwrap().body_of(entity).unwrap();
    assert_ne!(body, next);
    let mut entries = 0;
    let mut exits = 0;
    counting::assert_steady_state_each(
        &mut player,
        &mut game,
        |_| true,
        |player| {
            if let Some(events) = player.world().resource::<SensorEvents2d>() {
                for event in events.events() {
                    assert_eq!((event.sensor, event.visitor), (sensor, entity));
                    if event.began {
                        entries += 1;
                    } else {
                        exits += 1;
                    }
                }
            }
            let at = &mut player
                .world_mut()
                .get_mut::<Transform>(sensor)
                .unwrap()
                .translation
                .x;
            *at = 5.0 - *at;
        },
    );
    assert!(
        entries >= 100 && exits >= 100,
        "{entries} entries, {exits} exits"
    );
}
