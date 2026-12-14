//! Zero heap allocations per frame in steady state with active 2D lights, occluders,
//! normal-mapped sprites and unlit sprites (ADR 0125 E13-6 Stage 2). One test per file.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;
#[path = "common/counting.rs"]
mod counting;

use engine_app::{Light2d, Occluder2d, ShadowMode2d, Sprite};
use engine_core::math::{Quat, Vec2, Vec3};
use engine_ecs::{GlobalTransform, QueryState, Transform};
use engine_runtime::Camera;
use engine_scene::{
    AssetId, AssetMeta, AssetPaths, AssetRef, SpriteImport, TextureCompression, TextureImport,
};

#[global_allocator]
static GLOBAL: counting::CountingAllocator = counting::CountingAllocator;

#[test]
fn frames_with_moving_2d_lights_and_occluders_do_not_allocate() {
    let dir = std::env::temp_dir().join(format!("ofelia-lights2d-alloc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("art")).unwrap();

    let white: Vec<u8> = (0..16 * 16).flat_map(|_| [220u8, 220, 220, 255]).collect();
    let norm: Vec<u8> = (0..16 * 16).flat_map(|_| [128u8, 128, 255, 255]).collect();
    let white_png =
        engine_render::png::encode_png(16, 16, engine_render::png::PngFormat::Rgba, &white)
            .unwrap();
    let norm_png =
        engine_render::png::encode_png(16, 16, engine_render::png::PngFormat::Rgba, &norm).unwrap();
    std::fs::write(dir.join("art/lit.png"), &white_png).unwrap();
    std::fs::write(dir.join("art/lit_n.png"), &norm_png).unwrap();

    let mut paths = AssetPaths::new();
    let lit_id = AssetId::new();
    let norm_id = AssetId::new();
    paths.insert(AssetRef::file(lit_id), "art/lit.png");
    paths.insert(AssetRef::file(norm_id), "art/lit_n.png");
    let raw = TextureImport {
        compression: TextureCompression::Uncompressed,
    };
    AssetMeta {
        texture: raw,
        ..AssetMeta::default()
    }
    .write(&dir.join("art/lit_n.png"), norm_id)
    .unwrap();
    AssetMeta {
        texture: raw,
        sprite: SpriteImport {
            normal_map: AssetRef::file(norm_id),
            ..SpriteImport::default()
        },
        ..AssetMeta::default()
    }
    .write_with(&dir.join("art/lit.png"), lit_id, Some(&paths))
    .unwrap();

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.project = Some(dir.clone());
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    player.assets_mut().add_paths(&paths);

    let cam = player.world_mut().spawn((
        Transform::IDENTITY,
        Camera {
            priority: 1,
            ..Camera::orthographic(12.0)
        },
    ));
    for k in 0..64 {
        let x = (k % 8) as f32 * 1.5 - 5.25;
        let y = (k / 8) as f32 * 1.2 - 4.2;
        let mut sprite = Sprite::new(AssetRef::file(lit_id));
        if k % 8 == 0 {
            sprite.unlit = 1;
        }
        player.world_mut().spawn((
            Transform::from_xyz(x, y, 0.0),
            GlobalTransform::IDENTITY,
            sprite,
        ));
    }
    player.world_mut().spawn((
        Transform::IDENTITY,
        GlobalTransform::IDENTITY,
        Light2d::ambient(Vec3::splat(0.15), 1.0),
    ));
    for k in 0..8 {
        let x = (k as f32 - 3.5) * 1.6;
        let light = if k % 2 == 0 {
            Light2d::point(Vec3::new(1.0, 0.8, 0.6), 1.5, 4.0).with_shadow(ShadowMode2d::Filtered)
        } else {
            Light2d::spot(Vec3::new(0.6, 0.8, 1.0), 1.8, 5.0, 0.3, 0.6)
                .with_shadow(ShadowMode2d::Hard)
        };
        player.world_mut().spawn((
            Transform::from_xyz(x, 0.0, 0.0),
            GlobalTransform::IDENTITY,
            light,
        ));
    }
    for k in 0..6 {
        let x = (k as f32 - 2.5) * 2.0;
        let occ = if k % 2 == 0 {
            Occluder2d::box_shape(Vec2::new(0.3, 0.5))
        } else {
            Occluder2d::polygon(vec![
                Vec2::new(-0.3, -0.3),
                Vec2::new(0.3, -0.3),
                Vec2::new(0.0, 0.4),
            ])
        };
        player.world_mut().spawn((
            Transform::from_xyz(x, -1.5, 0.0),
            GlobalTransform::IDENTITY,
            occ,
        ));
    }

    let mut moving_lights = QueryState::<(&mut Transform, &Light2d)>::new(player.world_mut());
    let mut moving_occ = QueryState::<(&mut Transform, &Occluder2d)>::new(player.world_mut());
    let mut t = 0.0f32;

    for path in [Camera::LIGHT_PATH_DIRECT, Camera::LIGHT_PATH_TEXTURE] {
        player
            .world_mut()
            .get_mut::<Camera>(cam)
            .unwrap()
            .light_path_2d = path;
        counting::assert_steady_state_each(
            &mut player,
            &mut game,
            |p| p.sprites_recorded().0 >= 64,
            |p| {
                t += 0.02;
                let world = p.world_mut();
                moving_lights.for_each(world, |(tr, _)| {
                    tr.translation.y = t.sin() * 1.5;
                    tr.rotation = Quat::from_rotation_z(t);
                });
                moving_occ.for_each(world, |(tr, _)| {
                    tr.rotation = Quat::from_rotation_z(-t * 0.5);
                });
            },
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
