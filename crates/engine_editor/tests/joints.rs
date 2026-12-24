//! Editor Play/Stop parity and scene round-trip for 3D physics joints (E14.3 Stage 1 PR 3).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{
    BakedBrush, Game, Joint, JointDiagnostic, JointKind, JointTarget, Model, Player,
    PlayerSettings, Window,
};
use engine_core::math::{Quat, Vec3};
use engine_ecs::{Transform, World};
use engine_editor::{EditorGame, EditorOverlay};
use engine_physics::PhysicsSettings;
use engine_runtime::{Camera, Sun, look_rotation};
use engine_scene::{
    AssetId, AssetMeta, AssetPaths, AssetRef, Name, SaveOptions, SceneId, SceneRegistry,
    find_named, save_with,
};

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

fn cube() -> BakedBrush {
    let mut b = BakedBrush {
        tint: [0.8, 0.8, 0.8, 1.0],
        positions: Vec::new(),
        normals: Vec::new(),
        uvs: Vec::new(),
        indices: Vec::new(),
    };
    for axis in 0..3 {
        for sign in [-1.0f32, 1.0] {
            let mut n = [0.0; 3];
            n[axis] = sign;
            let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
            let first = b.positions.len() as u32;
            for (a, c) in [(-0.5, -0.5), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)] {
                let mut p = [0.0f32; 3];
                p[axis] = sign * 0.5;
                p[u] = a;
                p[v] = c;
                b.positions.push(p);
                b.normals.push(n);
                b.uvs.push([a, c]);
            }
            let quad: [u32; 6] = if sign > 0.0 {
                [0, 1, 2, 0, 2, 3]
            } else {
                [0, 2, 1, 0, 3, 2]
            };
            b.indices.extend(quad.iter().map(|i| first + i));
        }
    }
    b
}

fn frame(player: &mut Player, game: &mut EditorGame<NoGame>, overlay: &mut EditorOverlay) {
    player.frame_overlaid(game, Some(overlay)).unwrap();
    player.set_view_rect(game.view_rect());
    game.sync_assets(player);
}

#[test]
fn editor_play_simulates_3d_hinge_joint_and_stop_restores_scene() {
    let dir =
        std::env::temp_dir().join(format!("ofelia-editor-joints-play-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Dynamic cube model cooked from crate.glb + crate.colliders.ron.
    let baked = engine_app::bake::glb("Bar", &[cube()], &engine_app::grid_png());
    let (mesh, material) = baked.parts[0].clone();
    std::fs::write(dir.join("bar.glb"), &baked.bytes).unwrap();
    std::fs::write(dir.join("bar.colliders.ron"), "(bodies: Dynamic)").unwrap();
    let bar_id = AssetMeta::ensure(&dir.join("bar.glb")).unwrap();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(bar_id), "bar.glb");
    paths.insert(AssetRef::part(bar_id, &mesh), format!("bar.glb#{mesh}"));
    paths.insert(
        AssetRef::part(bar_id, &material),
        format!("bar.glb#{material}"),
    );

    // A hinged pendulum bar suspended off-centre from the static world: gravity swings it
    // around Z during Play while keeping the hinge anchor fixed, and Stop puts it back.
    let mut world = World::new();
    let bar = world.spawn((
        SceneId::new(),
        Name::new("PendulumBar"),
        Transform::from_xyz(1.0, 4.0, 0.0).with_scale(Vec3::new(2.0, 0.2, 0.2)),
        Model::new(
            AssetRef::part(bar_id, &mesh),
            AssetRef::part(bar_id, &material),
        ),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("PendulumHinge"),
        Transform::from_xyz(0.0, 4.0, 0.0),
        Joint {
            kind: JointKind::Hinge,
            body_a: bar,
            target: JointTarget::World,
            anchor_a: Vec3::new(-0.5, 0.0, 0.0),
            auto_target_anchor: true,
            axis: Vec3::Z,
            limits_enabled: true,
            min_limit: -core::f32::consts::FRAC_PI_2,
            max_limit: core::f32::consts::FRAC_PI_2,
            ..Joint::default()
        },
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Sun"),
        Transform::from_rotation(Quat::from_rotation_x(-1.0)),
        Sun {
            color: Vec3::splat(1.2),
            ambient: Vec3::splat(0.05),
        },
    ));
    let eye = Vec3::new(0.0, 4.0, 8.0);
    world.spawn((
        SceneId::new(),
        Name::new("Camera"),
        Transform::from_translation(eye).with_rotation(look_rotation(
            eye,
            Vec3::new(0.0, 4.0, 0.0),
            Vec3::Y,
        )),
        Camera::perspective(1.0, 0.05, 200.0),
    ));

    let mut text = String::new();
    save_with(
        &mut world,
        &SceneRegistry::from_program(),
        &SaveOptions {
            id: Some(AssetId::new()),
            assets: Some(&paths),
            prefabs: None,
        },
        &mut text,
    )
    .unwrap();
    std::fs::write(dir.join("main.scene"), &text).unwrap();

    let settings = PlayerSettings {
        title: String::from("editor joints play test"),
        window: Window::Offscreen {
            width: 1280,
            height: 720,
        },
        scene: Some("main.scene".into()),
        project: Some(dir.clone()),
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        physics: Some(PhysicsSettings {
            threads: 0,
            ..PhysicsSettings::default()
        }),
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
    player.assets_mut().add_paths(&paths);
    player.set_frame_time(Some(1.0 / 60.0));

    let bar_entity = find_named(player.world_mut(), "PendulumBar").unwrap();
    let hinge_entity = find_named(player.world_mut(), "PendulumHinge").unwrap();
    game.select(Some(hinge_entity));
    for _ in 0..10 {
        frame(&mut player, &mut game, &mut overlay);
    }
    let initial_transform = *player.world().get::<Transform>(bar_entity).unwrap();
    assert_eq!(initial_transform.translation, Vec3::new(1.0, 4.0, 0.0));

    // Enter Play: once the model collider cooks, gravity swings the hinged bar downward
    // around the fixed world pivot (0, 4, 0).
    assert!(game.run_command(player.world_mut(), "play.play"));
    let mut active_frames = 0usize;
    let mut last_diag = None;
    let mut last_body = None;
    let mut last_playing = false;
    for _ in 0..600 {
        frame(&mut player, &mut game, &mut overlay);
        last_playing = game.playing();
        let bar_now = find_named(player.world_mut(), "PendulumBar").unwrap();
        let hinge_now = find_named(player.world_mut(), "PendulumHinge").unwrap();
        last_body = player.physics().and_then(|p| p.model_body(bar_now));
        last_diag = player.physics().and_then(|p| p.joint_diagnostic(hinge_now));
        if last_diag == Some(JointDiagnostic::Active) {
            active_frames += 1;
            if active_frames >= 45 {
                break;
            }
        }
    }
    if active_frames < 45 {
        let bar_now = find_named(player.world_mut(), "PendulumBar").unwrap();
        let bar_model = player.world().get::<Model>(bar_now).copied();
        let bar_gt = player
            .world()
            .get::<engine_ecs::GlobalTransform>(bar_now)
            .copied();
        let path_found = bar_model.and_then(|m| {
            player
                .assets()
                .paths()
                .get(AssetRef::file(m.mesh.file))
                .map(str::to_owned)
        });
        let collider_state = bar_model.map(|m| player.assets_mut().collider(m.mesh));
        overlay.destroy(&mut player).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        panic!(
            "joint must become Active during Play (active_frames={active_frames}, playing={last_playing}, body={last_body:?}, diag={last_diag:?}, has_physics={}, path_found={path_found:?}, has_gt={}, collider={collider_state:?}, scene_text={text})",
            player.physics().is_some(),
            bar_gt.is_some()
        );
    }
    let bar_playing = find_named(player.world_mut(), "PendulumBar").unwrap();
    let playing_transform = *player.world().get::<Transform>(bar_playing).unwrap();
    assert!(
        playing_transform.translation.y < initial_transform.translation.y - 0.15,
        "pendulum bar should swing downward under gravity during Play: {:?}",
        playing_transform.translation
    );
    // Anchor at local (-0.5, 0, 0) * scale (2, 0.2, 0.2) = (-1, 0, 0) stays pinned at (0, 4, 0).
    let world_anchor = playing_transform.translation
        + playing_transform.rotation * (Vec3::new(-0.5, 0.0, 0.0) * playing_transform.scale);
    assert!(
        world_anchor.distance(Vec3::new(0.0, 4.0, 0.0)) < 0.08,
        "hinge anchor should remain pinned at (0, 4, 0): {:?}",
        world_anchor
    );

    // Stop restores the exact pre-Play scene transform and joint component.
    assert!(game.run_command(player.world_mut(), "play.stop"));
    for _ in 0..5 {
        frame(&mut player, &mut game, &mut overlay);
    }
    assert!(!game.playing());
    let bar_after = find_named(player.world_mut(), "PendulumBar").unwrap();
    let hinge_after = find_named(player.world_mut(), "PendulumHinge").unwrap();
    let restored_transform = *player.world().get::<Transform>(bar_after).unwrap();
    assert_eq!(
        restored_transform.translation,
        initial_transform.translation
    );
    assert_eq!(restored_transform.rotation, initial_transform.rotation);
    let restored_joint = *player.world().get::<Joint>(hinge_after).unwrap();
    assert_eq!(restored_joint.body_a, bar_after);
    assert_eq!(restored_joint.kind, JointKind::Hinge);
    assert_eq!(restored_joint.target, JointTarget::World);

    overlay.destroy(&mut player).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn editor_play_simulates_2d_revolute_joint_and_stop_restores_scene() {
    let dir = std::env::temp_dir().join(format!(
        "ofelia-editor-joints2d-play-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut world = World::new();
    let bar = world.spawn((
        SceneId::new(),
        Name::new("Pendulum2D"),
        Transform::from_xyz(1.0, 4.0, 0.0),
        engine_app::Collider2d {
            half_extents: engine_core::math::Vec2::new(1.0, 0.1),
            ..engine_app::Collider2d::default()
        },
        engine_app::Body2d {
            motion: engine_app::Motion2d::Dynamic,
        },
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Hinge2D"),
        Transform::from_xyz(0.0, 4.0, 0.0),
        engine_app::Joint2d {
            kind: engine_app::JointKind2d::Revolute,
            body_a: bar,
            target: JointTarget::World,
            anchor_a: engine_core::math::Vec2::new(-1.0, 0.0),
            auto_target_anchor: true,
            limits_enabled: true,
            min_limit: -core::f32::consts::FRAC_PI_2,
            max_limit: core::f32::consts::FRAC_PI_2,
            ..engine_app::Joint2d::default()
        },
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Camera"),
        Transform::from_xyz(0.0, 4.0, 10.0),
        Camera::orthographic(10.0),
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

    let settings = PlayerSettings {
        title: String::from("editor joints2d play test"),
        window: Window::Offscreen {
            width: 1280,
            height: 720,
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

    let bar_entity = find_named(player.world_mut(), "Pendulum2D").unwrap();
    let hinge_entity = find_named(player.world_mut(), "Hinge2D").unwrap();
    game.select(Some(hinge_entity));
    for _ in 0..10 {
        frame(&mut player, &mut game, &mut overlay);
    }
    let initial_transform = *player.world().get::<Transform>(bar_entity).unwrap();

    assert!(game.run_command(player.world_mut(), "play.play"));
    for _ in 0..45 {
        frame(&mut player, &mut game, &mut overlay);
    }
    assert!(game.playing());
    let hinge_now = find_named(player.world_mut(), "Hinge2D").unwrap();
    assert_eq!(
        player
            .physics2d()
            .and_then(|p| p.joint_diagnostic(hinge_now)),
        Some(JointDiagnostic::Active)
    );
    let bar_now = find_named(player.world_mut(), "Pendulum2D").unwrap();
    let playing_t = *player.world().get::<Transform>(bar_now).unwrap();
    assert!(
        playing_t.translation.y < initial_transform.translation.y - 0.15,
        "2D pendulum should swing down during Play: {:?}",
        playing_t.translation
    );
    let world_anchor = playing_t.translation + playing_t.rotation * Vec3::new(-1.0, 0.0, 0.0);
    assert!(
        world_anchor
            .truncate()
            .distance(engine_core::math::Vec2::new(0.0, 4.0))
            < 0.08,
        "2D revolute anchor should stay pinned at (0, 4): {:?}",
        world_anchor
    );

    assert!(game.run_command(player.world_mut(), "play.stop"));
    for _ in 0..5 {
        frame(&mut player, &mut game, &mut overlay);
    }
    assert!(!game.playing());
    let bar_after = find_named(player.world_mut(), "Pendulum2D").unwrap();
    let hinge_after = find_named(player.world_mut(), "Hinge2D").unwrap();
    assert_eq!(
        *player.world().get::<Transform>(bar_after).unwrap(),
        initial_transform
    );
    let restored = *player
        .world()
        .get::<engine_app::Joint2d>(hinge_after)
        .unwrap();
    assert_eq!(restored.body_a, bar_after);
    assert_eq!(restored.kind, engine_app::JointKind2d::Revolute);

    overlay.destroy(&mut player).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
