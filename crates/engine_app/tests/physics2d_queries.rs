//! The player's Luau stages see the scene's Box2D geometry (ADR 0125, E13-5).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use engine_app::{Collider2d, Window};
use engine_core::math::Vec3;
use engine_ecs::Transform;
use engine_scene::{AssetId, Name};
use engine_script::{BreakAction, Breakpoint, Hits};

const SCRIPT: &str = r#"local Queries = component("Queries", {})
local origin = vector.create(0, 0, 9)
local direction = vector.create(12, 0, 6)
local far_layer = physics2d.filter({63})
local round = { shape = "Circle", radius = 0.25 }

function Queries.on_start(self)
    local near, _, _, near_distance = physics2d.raycast(origin, direction, 10)
    local wall = world.find("Far")
    local hit, point, normal, distance = physics2d.raycast(origin, direction, 10, far_layer)
    assert(near == world.find("Near") and math.abs(near_distance - 0.5) < 0.001)
    assert(hit == wall and math.abs(distance - 2.5) < 0.001)
    assert(vector.magnitude(point - vector.create(2.5, 0, 0)) < 0.001)
    assert(normal == vector.create(-1, 0, 0))
    local cast_hit, _, _, cast_distance = physics2d.cast(round, origin, 0, direction, 10, far_layer)
    assert(cast_hit == wall and math.abs(cast_distance - 2.25) < 0.006)
    assert(physics2d.raycast(origin, direction, 10, physics2d.filter({63}, wall)) == nil)
    assert(physics2d.raycast(origin, vector.create(0, 0, 1), 10) == nil)
    assert(not pcall(physics2d.filter, {64}))
    local count = 0
    local area = { shape = "Box", half_extents = vector.create(2, 1, 0) }
    for other in physics2d.overlap(area, vector.create(2, 0, 1), 0, physics2d.filter(nil, near)) do
        assert(other == wall)
        count += 1
    end
    assert(count == 1)
    self.Transform.translation = vector.create(distance, 0, 0)
end

function Queries.on_tick(self)
    if self.Transform.translation.y == 0 then
        local _, _, _, after_resume = physics2d.raycast(origin, direction, 10, far_layer)
        self.Transform.translation += vector.create(0, assert(after_resume), 0)
    end
end

function Queries.on_frame(self)
    local _, _, _, distance = physics2d.raycast(origin, direction, 10, far_layer)
    local at = self.Transform.translation
    self.Transform.translation = vector.create(at.x, at.y, assert(distance))
end

return Queries
"#;

#[test]
fn the_first_tick_and_the_resumed_script_can_query_2d_colliders() {
    let root = std::env::temp_dir().join(format!("ofelia-query2d-{}", AssetId::new()));
    let folder = root.join("scripts");
    std::fs::create_dir_all(&folder).unwrap();
    let script_path = folder.join("queries.luau");
    std::fs::write(&script_path, SCRIPT).unwrap();
    let cleanup = || {
        std::fs::remove_file(&script_path).unwrap();
        std::fs::remove_dir(&folder).unwrap();
        let _ = std::fs::remove_dir(&root);
    };
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 96,
            height: 96,
        };
        settings.project = Some(root.clone());
    }) else {
        cleanup();
        return;
    };
    let spawn_wall = |player: &mut engine_app::Player, name, x, layer| {
        player.world_mut().spawn((
            Name::new(name),
            Transform::from_xyz(x, 0.0, 0.0),
            Collider2d {
                layer,
                ..Collider2d::default()
            },
        ))
    };
    spawn_wall(&mut player, "Near", 1.0, 0);
    let far = spawn_wall(&mut player, "Far", 3.0, 63);
    let probe = player.world_mut().spawn((Transform::IDENTITY,));
    player.set_interpreted_scripts(true);
    assert!(player.add_script(probe, "Queries"));
    player.set_script_debugging(true);
    let debugger = player.script_debugger().unwrap();
    let line = SCRIPT
        .lines()
        .position(|line| line.contains("local _, _, _, after_resume"))
        .unwrap() as u32
        + 1;
    debugger.set_breakpoints(
        "queries",
        vec![Breakpoint {
            line,
            action: BreakAction::Stop,
            condition: None,
            hits: Hits::Nth(1),
            enabled: true,
            only: Vec::new(),
        }],
    );

    player.set_frame_time(Some(1.0 / 64.0));
    player.frame(&mut game).unwrap();
    let stopped = player.script_stop().unwrap();
    assert_eq!((stopped.module.as_str(), stopped.line), ("queries", line));
    let position =
        |player: &engine_app::Player| player.world().get::<Transform>(probe).unwrap().translation;
    assert!(position(&player).abs_diff_eq(Vec3::new(2.5, 0.0, 0.0), 0.001));
    let watched = player
        .evaluate_script(
            0,
            "select(4, physics2d.raycast(origin, direction, 10, far_layer))",
        )
        .unwrap();
    assert_eq!(watched.value, "2.5");

    player
        .world_mut()
        .get_mut::<Transform>(far)
        .unwrap()
        .translation
        .x = 4.0;
    player.continue_script();
    player.frame(&mut game).unwrap();
    assert!(player.script_stop().is_none());
    let at = position(&player);
    assert!(at.abs_diff_eq(Vec3::new(2.5, 2.5, 3.5), 0.001), "{at:?}");

    player.set_script_debugging(false);
    player
        .world_mut()
        .get_mut::<Transform>(probe)
        .unwrap()
        .translation
        .y = 0.0;
    player.frame(&mut game).unwrap();
    let at = position(&player);
    assert!(at.abs_diff_eq(Vec3::new(2.5, 3.5, 3.5), 0.001), "{at:?}");

    drop(player);
    cleanup();
}
