//! Editor integration and visual parity for E13-6 Stage 2 (ADR 0125):
//! - Editor 2D view vs Player visual parity under the same orthographic camera in both
//!   `Camera::LIGHT_PATH_DIRECT` and `Camera::LIGHT_PATH_TEXTURE`.
//! - Add commands, undo/redo, and save/reload for `Light2d` and `Occluder2d`.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Game, Light2d, Occluder2d, Player, PlayerSettings, ShadowMode2d, Sprite, Window};
use engine_core::math::{Vec2, Vec3};
use engine_ecs::{Transform, World};
use engine_editor::{EditorGame, EditorOverlay};
use engine_runtime::Camera;
use engine_scene::{
    AssetId, AssetMeta, AssetPaths, AssetRef, Name, SaveOptions, SceneId, SceneRegistry,
    SpriteImport, TextureCompression, TextureImport,
};
use std::path::Path;

struct NoGame;
impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let data: Vec<u8> = (0..width * height).flat_map(|_| rgba).collect();
    engine_render::png::encode_png(width, height, engine_render::png::PngFormat::Rgba, &data)
        .unwrap()
}

fn frame_editor(player: &mut Player, game: &mut EditorGame<NoGame>, overlay: &mut EditorOverlay) {
    player.frame_overlaid(game, Some(overlay)).unwrap();
    player.set_view_rect(game.view_rect());
    game.sync_assets(player);
}

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

fn write_lit_2d_scene(dir: &Path, light_path_2d: u32) -> AssetPaths {
    std::fs::create_dir_all(dir.join("art")).unwrap();
    std::fs::write(
        dir.join("art/white.png"),
        solid_png(16, 16, [255, 255, 255, 255]),
    )
    .unwrap();
    let sprite_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(sprite_id), "art/white.png");
    AssetMeta {
        texture: TextureImport {
            compression: TextureCompression::Uncompressed,
        },
        sprite: SpriteImport::default(),
        ..AssetMeta::default()
    }
    .write(&dir.join("art/white.png"), sprite_id)
    .unwrap();

    let mut world = World::new();
    world.spawn((
        SceneId::new(),
        Name::new("MainCamera"),
        Transform::from_xyz(0.0, 0.0, 10.0),
        Camera::orthographic(10.0).with_light_path_2d(light_path_2d),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Floor"),
        Transform::from_xyz(0.0, 0.0, 0.0),
        Sprite::new(AssetRef::file(sprite_id)).with_size(Vec2::new(16.0, 10.0)),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Glow"),
        Transform::from_xyz(-4.0, 0.0, 0.0),
        Sprite::new(AssetRef::file(sprite_id))
            .with_size(Vec2::splat(2.0))
            .with_color([0.2, 0.8, 0.4, 1.0])
            .on_layer(1, 0)
            .with_unlit(true),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Ambient"),
        Transform::IDENTITY,
        Light2d::ambient(Vec3::splat(0.1), 1.0),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Lamp"),
        Transform::from_xyz(0.0, 0.0, 0.0),
        Light2d::point(Vec3::new(1.0, 0.9, 0.8), 1.5, 6.0)
            .with_height(1.0)
            .with_shadow(ShadowMode2d::Hard),
    ));
    world.spawn((
        SceneId::new(),
        Name::new("Pillar"),
        Transform::from_xyz(2.0, 0.0, 0.0),
        Occluder2d::box_shape(Vec2::new(0.4, 1.2)),
    ));

    let mut text = String::new();
    engine_scene::save_with(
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
    std::fs::write(dir.join("main.scene"), text).unwrap();
    paths
}

#[test]
fn editor_2d_view_matches_player_in_direct_and_texture_paths() {
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    for path in [Camera::LIGHT_PATH_DIRECT, Camera::LIGHT_PATH_TEXTURE] {
        let dir = std::env::temp_dir().join(format!(
            "ofelia-editor-lights2d-parity-{path}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = write_lit_2d_scene(&dir, path);

        // 1. Render in the Editor (2D viewport synced to scene camera's light_path_2d).
        let (ew, eh) = (1280u32, 720u32);
        let ed_settings = PlayerSettings {
            title: String::from("editor lights2d parity"),
            window: Window::Offscreen {
                width: ew,
                height: eh,
            },
            scene: Some("main.scene".into()),
            project: Some(dir.clone()),
            process_setup: false,
            pipeline_cache: Some(None),
            warm_up: false,
            validation: Some(true),
            ..PlayerSettings::default()
        };
        let mut ed_player = match Player::new(&ed_settings) {
            Ok(p) => p,
            Err(e) if !required => {
                println!("skipping (set ENGINE_REQUIRE_GPU=1 to make this an error): {e}");
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            Err(e) => panic!("GPU required but unavailable: {e}"),
        };
        let (mut ed_game, mut overlay) =
            engine_editor::editor(&mut ed_player, &ed_settings, |_| Ok(NoGame)).unwrap();
        ed_game.begin_session(&mut ed_player).unwrap();
        ed_player.set_frame_time(Some(1.0 / 60.0));
        // Hide editor overlays so only the lit 2D scene renders inside view_rect.
        ed_game.run_command(ed_player.world_mut(), "view.overlays");
        for _ in 0..8 {
            frame_editor(&mut ed_player, &mut ed_game, &mut overlay);
        }
        let rect = ed_game.view_rect().expect("editor viewport rect");
        let ed_rgba = ed_player
            .capture_overlaid(&mut ed_game, Some(&mut overlay))
            .unwrap()
            .unwrap();
        // Verify the editor's active (highest-priority) camera opened in 2D orthographic mode
        // and adopted the scene camera's light_path_2d.
        let (ed_cam_ortho, ed_cam_path, ed_cam_height, ed_cam_pos) = {
            let world = ed_player.world_mut();
            let mut q = engine_ecs::QueryState::<(&Camera, &Transform)>::new(world);
            q.iter_readonly(world)
                .filter(|(c, _)| c.is_active())
                .max_by_key(|(c, _)| c.priority)
                .map(|(c, t)| {
                    (
                        c.is_orthographic(),
                        Some(c.light_path_2d),
                        c.height,
                        t.translation,
                    )
                })
                .unwrap_or((false, None, 0.0, Vec3::ZERO))
        };
        assert!(
            ed_cam_ortho,
            "2D scene must open the editor in 2D orthographic view"
        );
        assert_eq!(
            ed_cam_path,
            Some(path),
            "editor 2D camera must match scene camera light_path_2d"
        );
        assert!(
            ed_cam_pos.x.abs() < 1e-4 && ed_cam_pos.y.abs() < 1e-4,
            "editor 2D camera should stay centered on (0, 0), got {ed_cam_pos:?}"
        );

        // Also test Add command + undo/redo for Point Light 2D and Occluder 2D inside Editor!
        let before = ed_player.world_mut().len();
        ed_game.run_command(ed_player.world_mut(), "scene.add.point_light_2d");
        assert_eq!(ed_player.world_mut().len(), before + 1);
        ed_game.run_command(ed_player.world_mut(), "scene.add.occluder_2d");
        assert_eq!(ed_player.world_mut().len(), before + 2);
        ed_game.run_command(ed_player.world_mut(), "edit.undo");
        assert_eq!(ed_player.world_mut().len(), before + 1);
        ed_game.run_command(ed_player.world_mut(), "edit.undo");
        assert_eq!(ed_player.world_mut().len(), before);
        ed_game.run_command(ed_player.world_mut(), "edit.redo");
        assert_eq!(ed_player.world_mut().len(), before + 1);

        ed_game.end_session(ed_player.world_mut());
        overlay.destroy(&mut ed_player).unwrap();
        drop(ed_player);

        // 2. Render the exact same scene in standalone Player at the exact same viewport
        //    dimensions and orthographic height as the editor's 2D camera!
        let (pw, ph) = (rect[2], rect[3]);
        let pl_settings = PlayerSettings {
            title: String::from("player lights2d parity"),
            window: Window::Offscreen {
                width: pw,
                height: ph,
            },
            scene: Some("main.scene".into()),
            project: Some(dir.clone()),
            process_setup: false,
            pipeline_cache: Some(None),
            warm_up: false,
            validation: Some(true),
            ..PlayerSettings::default()
        };
        let mut pl_player = Player::new(&pl_settings).unwrap();
        pl_player.assets_mut().add_paths(&paths);
        {
            let world = pl_player.world_mut();
            let mut q = engine_ecs::QueryState::<&mut Camera>::new(world);
            for cam in q.iter(world) {
                cam.height = ed_cam_height;
            }
        }
        let mut pl_game = NoGame;
        pl_player.set_frame_time(Some(1.0 / 60.0));
        for _ in 0..8 {
            pl_player.frame(&mut pl_game).unwrap();
        }
        let pl_rgba = pl_player.capture(&mut pl_game).unwrap().unwrap();

        // Compare key probes: lit center (0, 0), unlit green sprite (-4, 0), shadowed behind pillar (+3.5, 0).
        let world_to_local = |wx: f32| -> (u32, u32) {
            let ppu = ph as f32 / ed_cam_height;
            let lx = (pw as f32 * 0.5 + wx * ppu).round() as u32;
            (lx, ph / 2)
        };
        for (label, wx) in [
            ("lit center", 0.0),
            ("unlit sprite", -4.0),
            ("shadowed", 3.5),
        ] {
            let (lx, ly) = world_to_local(wx);
            let p_ed = pixel(&ed_rgba, ew, rect[0] + lx, rect[1] + ly);
            let p_pl = pixel(&pl_rgba, pw, lx, ly);
            for ch in 0..3 {
                assert!(
                    (i32::from(p_ed[ch]) - i32::from(p_pl[ch])).abs() <= 4,
                    "path={path} {label}: editor={p_ed:?} != player={p_pl:?}"
                );
            }
        }
        // Sanity check the probes actually saw lit > shadowed and unlit green!
        let (lx_lit, ly) = world_to_local(0.0);
        let (lx_sh, _) = world_to_local(3.5);
        let (lx_unlit, _) = world_to_local(-4.0);
        assert!(pixel(&pl_rgba, pw, lx_lit, ly)[0] > 180);
        assert!(pixel(&pl_rgba, pw, lx_sh, ly)[0] < 100);
        assert!(pixel(&pl_rgba, pw, lx_unlit, ly)[1] > 180);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
