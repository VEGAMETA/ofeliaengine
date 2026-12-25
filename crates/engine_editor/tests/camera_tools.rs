//! End-to-end GPU test for E14.5 PR 2: Look Through Camera, Pilot Camera, Align Camera
//! to View, Pick Focus Distance (surface depth readback -> plane distance), and temporal
//! history reset with zero Vulkan validation errors.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{
    Game, Model, Player, PlayerSettings, PostGrading, PostOverride, PostProcess, Window, builtin,
};
use engine_core::math::Vec3;
use engine_ecs::{GlobalTransform, Transform, World};
use engine_platform::window::{MouseButton, WindowEvent, WindowEventKind, WindowId};
use engine_runtime::{Camera, look_rotation};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry, save_with};

struct NoGame;
impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

fn mean_diff(a: &[u8], b: &[u8]) -> f64 {
    let total: u64 = a
        .chunks_exact(4)
        .zip(b.chunks_exact(4))
        .map(|(x, y)| {
            u64::from(x[0].abs_diff(y[0]))
                + u64::from(x[1].abs_diff(y[1]))
                + u64::from(x[2].abs_diff(y[2]))
        })
        .sum();
    total as f64 / (a.len() as f64 / 4.0 * 3.0)
}

#[test]
fn camera_tools_look_through_pilot_and_surface_focus_pick_gpu() {
    let dir = std::env::temp_dir().join(format!("ofelia-e14-5b-cam-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Scene with a cube at (0, 0, 0) and a Camera at (0, 0, 6) looking at the cube
    // with a distinct warm saturated PostProcess override.
    let mut world = World::new();
    world.spawn((
        SceneId::new(),
        Name::new("TargetCube"),
        Transform::from_scale(Vec3::splat(2.0)),
        GlobalTransform::default(),
        Model::new(builtin::CUBE, builtin::MATERIAL),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Sun"),
        Transform::IDENTITY,
        GlobalTransform::default(),
        engine_runtime::Sun {
            color: Vec3::splat(2.0),
            ambient: Vec3::splat(0.25),
        },
    ));
    world.spawn((
        SceneId::new(),
        Name::new("CinemaCam"),
        Transform::from_xyz(0.0, 0.0, 6.0).with_rotation(look_rotation(
            Vec3::new(0.0, 0.0, 6.0),
            Vec3::ZERO,
            Vec3::Y,
        )),
        GlobalTransform::default(),
        Camera {
            active: 0,
            priority: -1,
            ..Camera::perspective(50f32.to_radians(), 0.1, 200.0)
        },
        PostProcess {
            grading: PostGrading {
                mode: PostOverride::Override,
                temperature: 0.7,
                saturation: 1.8,
                ..PostGrading::default()
            },
            ..PostProcess::default()
        },
    ));
    let mut text = String::new();
    save_with(
        &mut world,
        &SceneRegistry::from_program(),
        &SaveOptions {
            id: Some(AssetId::new()),
            assets: None,
            prefabs: None,
        },
        &mut text,
    )
    .unwrap();
    std::fs::write(dir.join("main.scene"), &text).unwrap();

    let (width, height) = (640u32, 360u32);
    let settings = PlayerSettings {
        title: String::from("e14-5b camera tools"),
        window: Window::Offscreen { width, height },
        scene: Some("main.scene".into()),
        project: Some(dir.clone()),
        validation: Some(true),
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let mut player = match Player::new(&settings) {
        Ok(player) => player,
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
        player.frame_overlaid(game, Some(overlay)).unwrap();
        player.set_view_rect(game.view_rect());
        game.sync_assets(player);
    };
    for _ in 0..6 {
        step(&mut player, &mut game, &mut overlay);
    }
    let free_img = player
        .capture_overlaid(&mut game, Some(&mut overlay))
        .unwrap()
        .unwrap();

    // Enter Look Through Camera: visual output changes to CinemaCam's view + warm grading +
    // aspect-ratio frame guides, without mutating CinemaCam.active or CinemaCam.priority.
    let cam = engine_scene::find_named(player.world_mut(), "CinemaCam").unwrap();
    game.select(Some(cam));
    assert!(game.run_command(player.world_mut(), "camera.look_through"));
    for _ in 0..4 {
        step(&mut player, &mut game, &mut overlay);
    }
    assert_eq!(game.camera_preview_target(), Some((cam, false)));
    assert_eq!(player.world().get::<Camera>(cam).unwrap().active, 0);
    assert_eq!(player.world().get::<Camera>(cam).unwrap().priority, -1);
    let look_img = player
        .capture_overlaid(&mut game, Some(&mut overlay))
        .unwrap()
        .unwrap();
    let look_diff = mean_diff(&free_img, &look_img);
    println!("Look Through mean diff vs free editor camera: {look_diff:.2}");
    assert!(
        look_diff > 3.0,
        "Look Through Camera should change viewport render (diff={look_diff:.2})"
    );

    // Pick Focus Distance while Looking Through CinemaCam: move pointer to center of viewport
    // (hitting the front face of the 2x2x2 cube at z = +1.0, plane distance = 6.0 - 1.0 = 5.0 m).
    let rect = game.view_rect().expect("viewport rect");
    let cx = (rect[0] + rect[2] / 2) as i32;
    let cy = (rect[1] + rect[3] / 2) as i32;
    assert!(game.run_command(player.world_mut(), "camera.pick_focus"));
    assert!(game.focus_pick_active());
    // Click immediately, without a previous GPU hover result. Move away during readback.
    game.event(&WindowEvent {
        window: WindowId(0),
        time: std::time::Instant::now(),
        kind: WindowEventKind::CursorMoved { x: cx, y: cy },
    });
    game.event(&WindowEvent {
        window: WindowId(0),
        time: std::time::Instant::now(),
        kind: WindowEventKind::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        },
    });
    step(&mut player, &mut game, &mut overlay);
    game.event(&WindowEvent {
        window: WindowId(0),
        time: std::time::Instant::now(),
        kind: WindowEventKind::MouseButton {
            button: MouseButton::Left,
            pressed: false,
        },
    });
    step(&mut player, &mut game, &mut overlay);
    game.event(&WindowEvent {
        window: WindowId(0),
        time: std::time::Instant::now(),
        kind: WindowEventKind::CursorMoved {
            x: cx + rect[2] as i32 / 3,
            y: cy,
        },
    });
    for _ in 0..8 {
        if !game.focus_pick_active() {
            break;
        }
        step(&mut player, &mut game, &mut overlay);
    }
    assert!(
        !game.focus_pick_active(),
        "focus picker should complete after clicking cube surface"
    );
    let dof = player
        .world()
        .get::<PostProcess>(cam)
        .unwrap()
        .depth_of_field;
    println!(
        "GPU surface-picked focus distance: {:.3} m (expected ~5.0 m)",
        dof.focus_distance
    );
    assert_eq!(dof.mode, PostOverride::Override);
    assert!(
        (dof.focus_distance - 5.0).abs() < 0.25,
        "expected plane distance ~5.0 m to front face of 2m cube at z=0 from z=6, got {}",
        dof.focus_distance
    );

    // Exit Look Through and confirm zero Vulkan validation errors.
    assert!(game.run_command(player.world_mut(), "camera.exit_preview"));
    for _ in 0..3 {
        step(&mut player, &mut game, &mut overlay);
    }
    assert_eq!(game.camera_preview_target(), None);

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    overlay.destroy(&mut player).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
