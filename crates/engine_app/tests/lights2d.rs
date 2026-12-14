//! Stage 2 E13-6 integration tests (ADR 0125): scene/save/net compatibility, Luau
//! reflected fields and named constants, Player 2D lighting (Direct & Texture), unlit
//! sprites, zero-intensity active lights, Occluder2d transforms, BC5 packed & uncompressed
//! normal maps (slices, flip_x, nine-slice, size mismatch fallback), lazy normal loading,
//! and hot reload.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{
    FrameParts, Game, Light2d, LightKind2d, Occluder2d, OccluderShape2d, Player, PlayerSettings,
    ShadowMode2d, Sprite, Window,
};
use engine_core::math::{Quat, Vec2, Vec3};
use engine_ecs::{GlobalTransform, Transform, World};
use engine_runtime::Camera;
use engine_scene::{
    AssetId, AssetMeta, AssetPaths, AssetRef, LoadOptions, Name, SaveOptions, SceneId,
    SceneRegistry, SliceImport, SpriteFilter, SpriteImport, TextureCompression, TextureImport,
};

struct NoGame;
impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
    fn animate(&mut self, _parts: &mut FrameParts<'_>, _dt: f32) {}
}

fn solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let data: Vec<u8> = (0..width * height).flat_map(|_| rgba).collect();
    engine_render::png::encode_png(width, height, engine_render::png::PngFormat::Rgba, &data)
        .unwrap()
}

fn split_normal_png(width: u32, height: u32, left: [u8; 4], right: [u8; 4]) -> Vec<u8> {
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for _y in 0..height {
        for x in 0..width {
            data.extend_from_slice(if x < width / 2 { &left } else { &right });
        }
    }
    engine_render::png::encode_png(width, height, engine_render::png::PngFormat::Rgba, &data)
        .unwrap()
}

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

fn run_frames(player: &mut Player, count: usize) -> Vec<u8> {
    let mut game = NoGame;
    player.set_frame_time(Some(1.0 / 60.0));
    for _ in 0..count {
        player.frame(&mut game).unwrap();
    }
    player.capture(&mut game).unwrap().unwrap()
}

#[test]
fn scene_save_net_and_legacy_compatibility() {
    let registry = SceneRegistry::from_program();
    let mut world = World::new();
    let sprite_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(sprite_id), "art/hero.png");

    let e_cam = world.spawn((
        SceneId::new(),
        Name::new("Cam2D"),
        Transform::IDENTITY,
        Camera::orthographic(10.0).with_light_path_2d(Camera::LIGHT_PATH_TEXTURE),
    ));
    let e_sprite = world.spawn((
        SceneId::new(),
        Name::new("GlowSprite"),
        Transform::from_xyz(1.0, 2.0, 0.0),
        Sprite::new(AssetRef::file(sprite_id)).with_unlit(true),
    ));
    let e_spot = world.spawn((
        SceneId::new(),
        Name::new("Torch"),
        Transform::from_xyz(-2.0, 1.0, 0.0).with_rotation(Quat::from_rotation_z(0.5)),
        Light2d::spot(Vec3::new(1.0, 0.7, 0.3), 2.5, 8.0, 0.3, 0.7)
            .with_height(1.2)
            .with_shadow(ShadowMode2d::Filtered),
    ));
    let e_amb = world.spawn((
        SceneId::new(),
        Name::new("Night"),
        Transform::IDENTITY,
        Light2d::ambient(Vec3::new(0.05, 0.07, 0.12), 1.5),
    ));
    let e_occ = world.spawn((
        SceneId::new(),
        Name::new("ConcaveWall"),
        Transform::from_xyz(0.0, 0.0, 0.0),
        Occluder2d::polygon(vec![
            Vec2::new(0.0, 0.0),
            Vec2::new(2.0, 0.0),
            Vec2::new(2.0, 1.0),
            Vec2::new(1.0, 0.5),
            Vec2::new(0.0, 1.0),
        ]),
    ));
    let _e_chain = world.spawn((
        SceneId::new(),
        Name::new("Fence"),
        Transform::IDENTITY,
        Occluder2d::chain(vec![Vec2::new(-1.0, 0.0), Vec2::new(1.0, 0.0)]),
    ));

    // 1. Scene text round-trip.
    let mut text = String::new();
    engine_scene::save_with(
        &mut world,
        &registry,
        &SaveOptions {
            id: Some(AssetId::new()),
            assets: Some(&paths),
            prefabs: None,
        },
        &mut text,
    )
    .unwrap();
    let mut loaded = World::new();
    engine_scene::load_with(&mut loaded, &registry, &text, &LoadOptions::default()).unwrap();

    let cam = engine_scene::find_named(&mut loaded, "Cam2D").unwrap();
    assert_eq!(
        loaded.get::<Camera>(cam).unwrap().light_path_2d,
        Camera::LIGHT_PATH_TEXTURE
    );
    let sp = engine_scene::find_named(&mut loaded, "GlowSprite").unwrap();
    assert_eq!(loaded.get::<Sprite>(sp).unwrap().unlit, 1);
    let spot = engine_scene::find_named(&mut loaded, "Torch").unwrap();
    assert_eq!(
        loaded.get::<Light2d>(spot).unwrap(),
        world.get::<Light2d>(e_spot).unwrap()
    );
    let amb = engine_scene::find_named(&mut loaded, "Night").unwrap();
    assert_eq!(
        loaded.get::<Light2d>(amb).unwrap(),
        world.get::<Light2d>(e_amb).unwrap()
    );
    let occ = engine_scene::find_named(&mut loaded, "ConcaveWall").unwrap();
    assert_eq!(
        loaded.get::<Occluder2d>(occ).unwrap(),
        world.get::<Occluder2d>(e_occ).unwrap()
    );
    let chain = engine_scene::find_named(&mut loaded, "Fence").unwrap();
    let chain_val = loaded.get::<Occluder2d>(chain).unwrap();
    assert_eq!(chain_val.shape, OccluderShape2d::Polygon);
    assert!(!chain_val.closed);
    assert_eq!(chain_val.points.len(), 2);

    // 2. Legacy scene without `Sprite.unlit` or `Camera.light_path_2d` loads with defaults 0.
    let legacy = format!(
        "[scene version=3 id=00000000000000000000000000000001]\n\n\
         [entity 00000000000000000000000000000002]\n\
         Name = \"OldCam\"\n\
         Camera.projection = 1\n\
         Camera.height = 10\n\
         Camera.active = 1\n\
         [entity 00000000000000000000000000000003]\n\
         Name = \"OldSprite\"\n\
         Sprite.image = asset(\"art/hero.png\", {sprite_id})\n"
    );
    let mut legacy_world = World::new();
    engine_scene::load_with(
        &mut legacy_world,
        &registry,
        &legacy,
        &LoadOptions::default(),
    )
    .unwrap();
    let old_cam = engine_scene::find_named(&mut legacy_world, "OldCam").unwrap();
    assert_eq!(
        legacy_world.get::<Camera>(old_cam).unwrap().light_path_2d,
        Camera::LIGHT_PATH_DIRECT
    );
    let old_sprite = engine_scene::find_named(&mut legacy_world, "OldSprite").unwrap();
    assert_eq!(legacy_world.get::<Sprite>(old_sprite).unwrap().unlit, 0);

    // 3. Save-game round-trip (binary & text).
    let save_dir =
        std::env::temp_dir().join(format!("ofelia-save-lights2d-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&save_dir);
    std::fs::create_dir_all(&save_dir).unwrap();
    for (k, encoding) in [engine_app::Encoding::Text, engine_app::Encoding::Binary]
        .into_iter()
        .enumerate()
    {
        let save = engine_app::save::capture(&world, &engine_app::save::CaptureOptions::default());
        let path = save_dir.join(format!("slot-{k}.sav"));
        let header = engine_app::SaveHeader::default();
        engine_app::save::write_save(&path, &save, encoding, &header).unwrap();
        let (_, read) = engine_app::save::read_save(&path).unwrap();
        let mut restored = World::new();
        engine_app::save::apply_with(
            &mut restored,
            &read,
            &engine_app::save::ApplyOptions::default(),
        )
        .unwrap();
        let r_spot = engine_scene::find_named(&mut restored, "Torch").unwrap();
        assert_eq!(
            restored.get::<Light2d>(r_spot).unwrap(),
            world.get::<Light2d>(e_spot).unwrap()
        );
        let r_occ = engine_scene::find_named(&mut restored, "ConcaveWall").unwrap();
        assert_eq!(
            restored.get::<Occluder2d>(r_occ).unwrap(),
            world.get::<Occluder2d>(e_occ).unwrap()
        );
        let r_cam = engine_scene::find_named(&mut restored, "Cam2D").unwrap();
        assert_eq!(
            restored.get::<Camera>(r_cam).unwrap().light_path_2d,
            world.get::<Camera>(e_cam).unwrap().light_path_2d
        );
        let r_sp = engine_scene::find_named(&mut restored, "GlowSprite").unwrap();
        assert_eq!(
            restored.get::<Sprite>(r_sp).unwrap().unlit,
            world.get::<Sprite>(e_sprite).unwrap().unlit
        );
    }
    let _ = std::fs::remove_dir_all(&save_dir);

    // 4. NetSchema::replicate compatibility for Pod components.
    let schema = engine_app::netcode::NetSchema::new(1)
        .replicate::<Light2d>()
        .replicate::<Sprite>()
        .replicate::<Camera>();
    assert_eq!(schema.component_count(), 3);
}

#[test]
fn luau_scripts_edit_light2d_with_named_constants() {
    let defs = engine_app::script_types::definitions();
    assert!(
        defs.contains("declare Light2d: ComponentType & { POINT: number")
            && defs.contains("SHADOW_FILTERED: number"),
        "missing Light2d constants in ofelia.d.luau"
    );
    assert!(
        defs.contains("declare Camera: ComponentType & {")
            && defs.contains("LIGHT_PATH_TEXTURE: number"),
        "missing Camera constants in ofelia.d.luau"
    );

    let dir = std::env::temp_dir().join(format!("ofelia-luau-lights2d-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/flicker.luau"),
        r#"--!strict
local Flicker = component("Flicker", { boost = 2.5 })

function Flicker.on_tick(self, _dt: number)
    self.Light2d.kind = Light2d.SPOT
    self.Light2d.shadow = Light2d.SHADOW_FILTERED
    self.Light2d.color = vector.create(1.0, 0.5, 0.25)
    self.Light2d.intensity = self.boost
    self.Light2d.radius = 9.0
    self.Sprite.unlit = 1
    self.Camera.light_path_2d = Camera.LIGHT_PATH_TEXTURE
end

return Flicker
"#,
    )
    .unwrap();
    let mut world = World::new();
    let mut scripts =
        engine_app::scripts::Scripts::load(&mut world, &dir, &dir.join("scripts")).unwrap();
    let e = world.spawn((
        Transform::IDENTITY,
        Light2d::default(),
        Sprite::default(),
        Camera::orthographic(10.0),
    ));
    scripts.add(&mut world, e, "Flicker");
    scripts.tick(&mut world, 1.0 / 60.0);

    let light = world.get::<Light2d>(e).unwrap();
    assert_eq!(light.kind(), LightKind2d::Spot);
    assert_eq!(light.shadow(), ShadowMode2d::Filtered);
    assert_eq!(light.color, Vec3::new(1.0, 0.5, 0.25));
    assert_eq!(light.intensity, 2.5);
    assert_eq!(light.radius, 9.0);
    assert_eq!(world.get::<Sprite>(e).unwrap().unlit, 1);
    assert_eq!(
        world.get::<Camera>(e).unwrap().light_path_2d,
        Camera::LIGHT_PATH_TEXTURE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn player_2d_lighting_end_to_end_bc5_uncompressed_unlit_and_hot_reload() {
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let dir = std::env::temp_dir().join(format!("ofelia-player-lights2d-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();

    // Base sprites + companion normal maps:
    // - white_bc5.png + white_bc5_n.png (Auto -> cooked as BC5 in derived.pack!)
    // - white_raw.png + white_raw_n.png (Uncompressed -> raw RGBA8 linear!)
    // - mismatch.png (16x16) + mismatch_n.png (8x8 -> incompatible size -> falls back to flat)
    // - sheet.png (32x16, two 16x16 slices + 9-slice border) + sheet_n.png (32x16 uncompressed:
    //   slice 0 faces +X, slice 1 faces -X).
    let white16 = solid_png(16, 16, [255, 255, 255, 255]);
    let painted16 = solid_png(16, 16, [200, 100, 50, 255]);
    let norm_right16 = solid_png(16, 16, [255, 128, 128, 255]);
    let norm_left16 = solid_png(16, 16, [0, 128, 128, 255]);
    let norm_small8 = solid_png(8, 8, [255, 128, 128, 255]);
    let sheet_albedo = solid_png(32, 16, [255, 255, 255, 255]);
    let sheet_norm = split_normal_png(32, 16, [255, 128, 128, 255], [0, 128, 128, 255]);

    std::fs::write(dir.join("art/painted.png"), &painted16).unwrap();
    std::fs::write(dir.join("art/white_bc5.png"), &white16).unwrap();
    std::fs::write(dir.join("art/white_bc5_n.png"), &norm_right16).unwrap();
    std::fs::write(dir.join("art/white_raw.png"), &white16).unwrap();
    std::fs::write(dir.join("art/white_raw_n.png"), &norm_right16).unwrap();
    std::fs::write(dir.join("art/mismatch.png"), &white16).unwrap();
    std::fs::write(dir.join("art/mismatch_n.png"), &norm_small8).unwrap();
    std::fs::write(dir.join("art/sheet.png"), &sheet_albedo).unwrap();
    std::fs::write(dir.join("art/sheet_n.png"), &sheet_norm).unwrap();

    let mut paths = AssetPaths::new();
    let painted_id = AssetId::new();
    let bc5_id = AssetId::new();
    let bc5_n_id = AssetId::new();
    let raw_id = AssetId::new();
    let raw_n_id = AssetId::new();
    let mis_id = AssetId::new();
    let mis_n_id = AssetId::new();
    let sheet_id = AssetId::new();
    let sheet_n_id = AssetId::new();

    for (id, rel) in [
        (painted_id, "art/painted.png"),
        (bc5_id, "art/white_bc5.png"),
        (bc5_n_id, "art/white_bc5_n.png"),
        (raw_id, "art/white_raw.png"),
        (raw_n_id, "art/white_raw_n.png"),
        (mis_id, "art/mismatch.png"),
        (mis_n_id, "art/mismatch_n.png"),
        (sheet_id, "art/sheet.png"),
        (sheet_n_id, "art/sheet_n.png"),
    ] {
        paths.insert(AssetRef::file(id), rel);
    }

    let write_meta = |rel: &str, id: AssetId, meta: AssetMeta| {
        meta.write_with(&dir.join(rel), id, Some(&paths)).unwrap();
    };
    let uncompressed_tex = TextureImport {
        compression: TextureCompression::Uncompressed,
    };

    write_meta(
        "art/painted.png",
        painted_id,
        AssetMeta {
            texture: uncompressed_tex,
            sprite: SpriteImport {
                normal_map: AssetRef::file(raw_n_id),
                filter: SpriteFilter::Nearest,
                ..SpriteImport::default()
            },
            ..AssetMeta::default()
        },
    );
    write_meta("art/white_bc5_n.png", bc5_n_id, AssetMeta::default());
    write_meta(
        "art/white_bc5.png",
        bc5_id,
        AssetMeta {
            texture: uncompressed_tex,
            sprite: SpriteImport {
                normal_map: AssetRef::file(bc5_n_id),
                filter: SpriteFilter::Nearest,
                ..SpriteImport::default()
            },
            ..AssetMeta::default()
        },
    );
    write_meta(
        "art/white_raw_n.png",
        raw_n_id,
        AssetMeta {
            texture: uncompressed_tex,
            ..AssetMeta::default()
        },
    );
    write_meta(
        "art/white_raw.png",
        raw_id,
        AssetMeta {
            texture: uncompressed_tex,
            sprite: SpriteImport {
                normal_map: AssetRef::file(raw_n_id),
                filter: SpriteFilter::Nearest,
                ..SpriteImport::default()
            },
            ..AssetMeta::default()
        },
    );
    write_meta(
        "art/mismatch_n.png",
        mis_n_id,
        AssetMeta {
            texture: uncompressed_tex,
            ..AssetMeta::default()
        },
    );
    write_meta(
        "art/mismatch.png",
        mis_id,
        AssetMeta {
            texture: uncompressed_tex,
            sprite: SpriteImport {
                normal_map: AssetRef::file(mis_n_id),
                filter: SpriteFilter::Nearest,
                ..SpriteImport::default()
            },
            ..AssetMeta::default()
        },
    );
    write_meta(
        "art/sheet_n.png",
        sheet_n_id,
        AssetMeta {
            texture: uncompressed_tex,
            ..AssetMeta::default()
        },
    );
    write_meta(
        "art/sheet.png",
        sheet_id,
        AssetMeta {
            texture: uncompressed_tex,
            sprite: SpriteImport {
                normal_map: AssetRef::file(sheet_n_id),
                filter: SpriteFilter::Nearest,
                slices: vec![
                    SliceImport {
                        name: String::from("right"),
                        rect: [0, 0, 16, 16],
                        pivot: [0.5, 0.5],
                        border: [4, 4, 4, 4],
                    },
                    SliceImport {
                        name: String::from("left"),
                        rect: [16, 0, 16, 16],
                        pivot: [0.5, 0.5],
                        border: [4, 4, 4, 4],
                    },
                ],
                ..SpriteImport::default()
            },
            ..AssetMeta::default()
        },
    );

    // Cook derived.pack via engine_build so white_bc5_n.png is loaded as REAL packed BC5!
    let mut plan = engine_build::Plan::default();
    for rel in [
        "art/painted.png",
        "art/white_bc5.png",
        "art/white_bc5_n.png",
        "art/white_raw.png",
        "art/white_raw_n.png",
        "art/mismatch.png",
        "art/mismatch_n.png",
        "art/sheet.png",
        "art/sheet_n.png",
    ] {
        plan.files.insert(String::from(rel));
    }
    let ddc = dir.join(".ofelia/ddc");
    let pack = dir.join("derived.pack");
    let derived = engine_build::derived::derived_pack(&dir, &plan, &ddc, &pack, None).unwrap();
    assert!(
        derived.left_out.contains("art/white_bc5_n.png"),
        "BC5 normal map should be packed in derived.pack: {:?}",
        derived.left_out
    );
    // Remove raw PNG of white_bc5_n.png to prove the player loads the BC5 entry from derived.pack!
    std::fs::remove_file(dir.join("art/white_bc5_n.png")).unwrap();

    let (w, h) = (320u32, 180u32);
    let settings = PlayerSettings {
        title: String::from("engine_app lights2d test"),
        window: Window::Offscreen {
            width: w,
            height: h,
        },
        project: Some(dir.clone()),
        derived_data: Some(pack),
        validation: Some(true),
        pipeline_cache: Some(None),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let mut player = match Player::new(&settings) {
        Ok(p) => p,
        Err(e) if !required => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to make this an error): {e}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    };
    player.assets_mut().add_paths(&paths);

    // 1. Unlit scene (no Light2d): exact painted color, AND companion normal map NOT loaded!
    let cam = player.world_mut().spawn((
        Transform::IDENTITY,
        Camera {
            priority: 1,
            ..Camera::orthographic(10.0)
        },
    ));
    let sp_painted = player.world_mut().spawn((
        Transform::from_xyz(0.0, 0.0, 0.0),
        GlobalTransform::IDENTITY,
        Sprite::new(AssetRef::file(painted_id)).with_size(Vec2::splat(2.0)),
    ));
    let unlit_img = run_frames(&mut player, 6);
    let center = pixel(&unlit_img, w, w / 2, h / 2);
    assert!(
        (i32::from(center[0]) - 200).abs() <= 2
            && (i32::from(center[1]) - 100).abs() <= 2
            && (i32::from(center[2]) - 50).abs() <= 2,
        "unlit scene must keep exact painted color: {center:?}"
    );
    assert!(
        !player
            .assets()
            .sprite_normal_loaded(AssetRef::file(painted_id)),
        "normal map must not load in completely unlit scenes"
    );

    // 2. Active zero-intensity Light2d keeps scene lit (dark), never snaps to unlit!
    let light_ent = player.world_mut().spawn((
        Transform::from_xyz(0.0, 0.0, 0.0),
        GlobalTransform::IDENTITY,
        Light2d::point(Vec3::ONE, 0.0, 10.0),
    ));
    let dark_img = run_frames(&mut player, 4);
    let dark_px = pixel(&dark_img, w, w / 2, h / 2);
    assert!(
        dark_px[0] < 3 && dark_px[1] < 3 && dark_px[2] < 3,
        "active zero-intensity light must stay dark (lit mode): {dark_px:?}"
    );

    // Setting Sprite.unlit = 1 restores exact painted color even under zero-intensity light!
    player
        .world_mut()
        .get_mut::<Sprite>(sp_painted)
        .unwrap()
        .unlit = 1;
    let unlit_flag_img = run_frames(&mut player, 4);
    let unlit_flag_px = pixel(&unlit_flag_img, w, w / 2, h / 2);
    assert!(
        (i32::from(unlit_flag_px[0]) - 200).abs() <= 2
            && (i32::from(unlit_flag_px[1]) - 100).abs() <= 2
            && (i32::from(unlit_flag_px[2]) - 50).abs() <= 2,
        "Sprite.unlit must ignore lighting and stay exact painted color: {unlit_flag_px:?}"
    );
    player.world_mut().despawn(sp_painted);

    // 3. Lit scene testing BC5 packed normal, uncompressed normal, slice+flip_x+nine-slice,
    //    size mismatch fallback, and Occluder2d shadow in BOTH Direct and Texture paths!
    // Directional light shining left (-X, i.e., entity rotated 180 deg around Z from +X)
    // illuminates +X normals and leaves -X normals dark!
    *player.world_mut().get_mut::<Transform>(light_ent).unwrap() =
        Transform::IDENTITY.with_rotation(Quat::from_rotation_z(core::f32::consts::PI));
    *player.world_mut().get_mut::<Light2d>(light_ent).unwrap() =
        Light2d::directional(Vec3::ONE, 1.5).with_shadow(ShadowMode2d::Hard);

    // Place 4 unoccluded test sprites on row y = +2.0, and 1 shadowed sprite behind a
    // scaled/reflected Occluder2d box on row y = -2.5 (so the -X directional shadow only
    // hits the lower row):
    // (-6, +2): BC5 packed normal (+X) -> BRIGHT
    // (-2, +2): uncompressed raw normal (+X) -> BRIGHT (matches BC5!)
    // (+2, +2): sheet slice 1 (-X) -> DARK; with flip_x = 1 -> BRIGHT!
    // (+6, +2): mismatch normal (8x8 on 16x16) -> falls back to flat (0,0,1) -> BRIGHT
    // ( 0,-2.5): plain sprite behind scaled/reflected Occluder2d at (+3.0,-2.5) -> SHADOWED
    let _sp_bc5 = player.world_mut().spawn((
        Transform::from_xyz(-6.0, 2.0, 0.0),
        GlobalTransform::IDENTITY,
        Sprite::new(AssetRef::file(bc5_id)).with_size(Vec2::splat(2.0)),
    ));
    let _sp_raw = player.world_mut().spawn((
        Transform::from_xyz(-2.0, 2.0, 0.0),
        GlobalTransform::IDENTITY,
        Sprite::new(AssetRef::file(raw_id)).with_size(Vec2::splat(2.0)),
    ));
    let sp_sheet = player.world_mut().spawn((
        Transform::from_xyz(2.0, 2.0, 0.0),
        GlobalTransform::IDENTITY,
        Sprite {
            frame: 1,
            mode: Sprite::SLICED,
            size: Vec2::new(2.0, 2.0),
            ..Sprite::new(AssetRef::file(sheet_id))
        },
    ));
    let _sp_mis = player.world_mut().spawn((
        Transform::from_xyz(6.0, 2.0, 0.0),
        GlobalTransform::IDENTITY,
        Sprite::new(AssetRef::file(mis_id)).with_size(Vec2::splat(2.0)),
    ));
    let _sp_shadowed = player.world_mut().spawn((
        Transform::from_xyz(0.0, -2.5, 0.0),
        GlobalTransform::IDENTITY,
        Sprite::new(AssetRef::file(painted_id)).with_size(Vec2::splat(2.0)),
    ));
    let _occ = player.world_mut().spawn((
        Transform::from_xyz(3.0, -2.5, 0.0).with_scale(Vec3::new(-1.0, 1.5, 1.0)),
        GlobalTransform::IDENTITY,
        Occluder2d::box_shape(Vec2::new(0.25, 1.0)),
    ));

    // Convert world (x, y) -> pixel (px, py) for ortho height 10.0 on 320x180 (18 px/m).
    let ppu = h as f32 / 10.0;
    let px_xy = |wx: f32, wy: f32| -> (u32, u32) {
        (
            (w as f32 * 0.5 + wx * ppu).round() as u32,
            (h as f32 * 0.5 - wy * ppu).round() as u32,
        )
    };

    for path in [Camera::LIGHT_PATH_DIRECT, Camera::LIGHT_PATH_TEXTURE] {
        player
            .world_mut()
            .get_mut::<Camera>(cam)
            .unwrap()
            .light_path_2d = path;
        player
            .world_mut()
            .get_mut::<Sprite>(sp_sheet)
            .unwrap()
            .flip_x = 0;
        let img = run_frames(&mut player, 10);
        let (x, y) = px_xy(-6.0, 2.0);
        let bc5_v = pixel(&img, w, x, y)[0];
        let (x, y) = px_xy(-2.0, 2.0);
        let raw_v = pixel(&img, w, x, y)[0];
        let (x, y) = px_xy(2.0, 2.0);
        let sheet_unflipped = pixel(&img, w, x, y)[0];
        let (x, y) = px_xy(6.0, 2.0);
        let mis_v = pixel(&img, w, x, y)[0];
        let (x, y) = px_xy(0.0, -2.5);
        let shadowed_v = pixel(&img, w, x, y)[0];

        assert!(
            bc5_v > 200 && raw_v > 200 && (i32::from(bc5_v) - i32::from(raw_v)).abs() <= 4,
            "path={path}: packed BC5 ({bc5_v}) and uncompressed ({raw_v}) normals must match and be bright"
        );
        assert!(
            sheet_unflipped < 10,
            "path={path}: sheet slice 1 (-X normal) facing away from -X light must be dark: {sheet_unflipped}"
        );
        assert!(
            mis_v > 120,
            "path={path}: mismatched normal map must fall back to flat normal: {mis_v}"
        );
        assert!(
            shadowed_v < 10,
            "path={path}: scaled/reflected Occluder2d must shadow sprite: {shadowed_v}"
        );

        // Flip X on the nine-sliced frame 1: normal flips from -X to +X -> becomes bright!
        player
            .world_mut()
            .get_mut::<Sprite>(sp_sheet)
            .unwrap()
            .flip_x = 1;
        let flipped_img = run_frames(&mut player, 4);
        let (x, y) = px_xy(2.0, 2.0);
        let sheet_flipped = pixel(&flipped_img, w, x, y)[0];
        assert!(
            sheet_flipped > 200,
            "path={path}: flip_x on nine-sliced sprite must mirror normal to +X: {sheet_flipped}"
        );
    }

    // 4. Hot reload: overwrite white_raw_n.png with -X normal and notify Assets::changed.
    std::fs::write(dir.join("art/white_raw_n.png"), &norm_left16).unwrap();
    player
        .world_mut()
        .get_mut::<Camera>(cam)
        .unwrap()
        .light_path_2d = Camera::LIGHT_PATH_DIRECT;
    player.asset_changed(raw_n_id, "art/white_raw_n.png");
    let reloaded_img = run_frames(&mut player, 10);
    let (x, y) = px_xy(-2.0, 2.0);
    let raw_after_reload = pixel(&reloaded_img, w, x, y)[0];
    assert!(
        raw_after_reload < 10,
        "hot-reloaded normal map (-X) should darken sprite: {raw_after_reload}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
