//! GPU integration test for E14.4 PR 1 lighting authoring tools in `engine_editor`:
//! - Spawning `ReflectionProbe`, `GiVolume`, and `SceneEnvironment` in the editor
//! - `Recapture Probe`, `Recapture All`, and `Refresh GI` commands wired to `Player`
//! - `View → GI Probes` overlay toggle
//! - Play / Stop preserving authored lighting entities cleanly.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Game, Model, Player, PlayerSettings, Window, builtin};
use engine_core::math::Vec3;
use engine_ecs::{GlobalTransform, Transform, World};
use engine_runtime::{GiVolume, ReflectionProbe, SceneEnvironment, SceneSky};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry, save_with};

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

#[test]
fn editor_lighting_tools_refresh_probes_gi_and_survive_play_stop() {
    let dir = std::env::temp_dir().join(format!("ofelia-editor-lighting-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut world = World::new();
    world.spawn((
        SceneId::new(),
        Name::new("Floor"),
        Transform::from_xyz(0.0, -0.5, 0.0),
        Model::new(builtin::CUBE, builtin::MATERIAL),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Room Probe"),
        Transform::from_xyz(0.0, 1.5, 0.0),
        ReflectionProbe::new(Vec3::new(4.0, 2.0, 4.0)),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Level GI"),
        Transform::from_xyz(0.0, 1.5, 0.0),
        GiVolume::new(Vec3::new(4.0, 2.0, 4.0), 2.0),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Environment"),
        Transform::IDENTITY,
        SceneEnvironment {
            sky: Some(SceneSky::default()),
            fog: None,
        },
    ));
    let mut text = String::new();
    let options = SaveOptions {
        id: Some(AssetId::new()),
        assets: None,
        prefabs: None,
    };
    save_with(
        &mut world,
        &SceneRegistry::from_program(),
        &options,
        &mut text,
    )
    .unwrap();
    std::fs::write(dir.join("main.scene"), &text).unwrap();

    let settings = PlayerSettings {
        title: String::from("editor lighting tools"),
        window: Window::Offscreen {
            width: 800,
            height: 600,
        },
        scene: Some("main.scene".into()),
        project: Some(dir.clone()),
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let mut player = match Player::new(&settings) {
        Ok(p) => p,
        Err(e) if !required => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to make this an error): {e}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    };
    let (mut game, mut overlay) =
        engine_editor::editor(&mut player, &settings, |_| Ok(NoGame)).unwrap();
    player.set_frame_time(Some(1.0 / 60.0));

    let step = |player: &mut Player,
                game: &mut engine_editor::EditorGame<NoGame>,
                overlay: &mut engine_editor::EditorOverlay| {
        if let Some(report) = player.frame_overlaid(game, Some(overlay)).unwrap() {
            game.note_frame(&report, player);
        }
        player.set_view_rect(game.view_rect());
        game.sync_assets(player);
    };

    for _ in 0..8 {
        step(&mut player, &mut game, &mut overlay);
    }

    let status = game.lighting_status();
    assert_eq!(status.reflection_probes, 1);
    assert!(status.reflection_probe_limit >= 1);
    if status.ray_queries {
        assert!(status.gi_active);
        assert!(status.gi_probe_count > 0);
        assert!(status.gi_vram_bytes > 0);
    }

    // View -> GI Probes shows markers even with nothing selected.
    game.select(None);
    step(&mut player, &mut game, &mut overlay);
    assert_eq!(game.gi_probe_line_count(), 0);
    assert!(game.run_command(player.world_mut(), "view.gi_probes"));
    step(&mut player, &mut game, &mut overlay);
    assert!(game.gi_probe_line_count() > 0);

    // Recapture selected probe + Refresh GI commands.
    let probe = engine_scene::find_named(player.world_mut(), "Room Probe").unwrap();
    game.select(Some(probe));
    assert!(game.run_command(player.world_mut(), "lighting.recapture_probe"));
    step(&mut player, &mut game, &mut overlay);
    assert!(game.run_command(player.world_mut(), "lighting.recapture_all"));
    if status.ray_queries {
        assert!(game.run_command(player.world_mut(), "lighting.refresh_gi"));
    }
    step(&mut player, &mut game, &mut overlay);

    // Switch through all 5 GPU lighting diagnostic modes in Edit mode and verify Player tracks them.
    for (cmd, expected) in [
        (
            "view.direct_lighting",
            engine_app::LightingDebugMode::DirectLighting,
        ),
        (
            "view.indirect_gi",
            engine_app::LightingDebugMode::IndirectGi,
        ),
        (
            "view.reflections",
            engine_app::LightingDebugMode::Reflections,
        ),
        (
            "view.lighting_gi_probes",
            engine_app::LightingDebugMode::GiProbes,
        ),
        (
            "view.probe_status",
            engine_app::LightingDebugMode::ProbeStatus,
        ),
    ] {
        assert!(game.run_command(player.world_mut(), cmd), "command {cmd}");
        step(&mut player, &mut game, &mut overlay);
        assert_eq!(game.lighting_debug_mode(), expected);
        assert_eq!(player.lighting_debug(), expected);
    }

    // Play / Stop round-trip forces Lit during Play and restores the editor debug mode on Stop,
    // while preserving lighting components and runtime state.
    assert!(game.run_command(player.world_mut(), "play.play"));
    for _ in 0..4 {
        step(&mut player, &mut game, &mut overlay);
    }
    assert_eq!(
        player.lighting_debug(),
        engine_app::LightingDebugMode::Lit,
        "Play mode must render Lit even when editor debug mode is active"
    );
    assert!(game.run_command(player.world_mut(), "play.stop"));
    for _ in 0..4 {
        step(&mut player, &mut game, &mut overlay);
    }
    assert_eq!(
        player.lighting_debug(),
        engine_app::LightingDebugMode::ProbeStatus,
        "Stop must restore the editor's active lighting debug mode"
    );
    assert!(game.run_command(player.world_mut(), "view.lit"));
    step(&mut player, &mut game, &mut overlay);
    assert_eq!(player.lighting_debug(), engine_app::LightingDebugMode::Lit);
    let probe_after = engine_scene::find_named(player.world_mut(), "Room Probe").unwrap();
    let gi_after = engine_scene::find_named(player.world_mut(), "Level GI").unwrap();
    assert!(
        player
            .world_mut()
            .get::<ReflectionProbe>(probe_after)
            .is_some()
    );
    assert!(player.world_mut().get::<GiVolume>(gi_after).is_some());
    assert!(
        player
            .world_mut()
            .get::<GlobalTransform>(gi_after)
            .is_some()
    );

    overlay.destroy(&mut player).unwrap();
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}
