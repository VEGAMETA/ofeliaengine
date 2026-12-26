//! Steady-state zero-allocation test with an active looping `VideoSource` (E14.6b).
//! Runs in its own test binary so `CountingAllocator` sees no concurrent test threads.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;
#[path = "common/counting.rs"]
mod counting;

use engine_app::{VideoSource, VideoStatus, Window};
use engine_core::math::Vec3;
use engine_ecs::{GlobalTransform, Transform};
use engine_render::material::MaterialDesc;
use engine_render::mesh::cube;
use engine_runtime::MeshRenderer;
use engine_scene::{AssetId, AssetPaths, AssetRef};

#[global_allocator]
static GLOBAL: counting::CountingAllocator = counting::CountingAllocator;

const CLIP: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../engine_video/tests/clips/svt_8bit_320x180.webm"
);

#[test]
fn playing_video_source_steady_state_frames_do_not_allocate() {
    let dir = std::env::temp_dir().join(format!(
        "ofelia-e14-6b-zero-alloc-video-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("videos")).unwrap();
    std::fs::write(dir.join("videos/clip.webm"), std::fs::read(CLIP).unwrap()).unwrap();

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 160,
            height: 120,
        };
        settings.video_decode = true;
        settings.project = Some(dir.clone());
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };

    let clip_id = AssetId::new();
    let mut paths = AssetPaths::new();
    paths.insert(AssetRef::file(clip_id), String::from("videos/clip.webm"));
    player.assets_mut().add_paths(&paths);

    let screen = {
        let setup = player.setup();
        let mat = setup
            .materials
            .add(MaterialDesc::solid([0.2, 0.2, 0.2], 0.0, 1.0));
        let mesh = setup.geometry.add_mesh(&cube().as_data()).unwrap();
        setup.world.spawn((
            Transform::from_xyz(0.0, 1.0, 0.0).with_scale(Vec3::new(2.0, 1.2, 0.05)),
            GlobalTransform::IDENTITY,
            MeshRenderer::new(mesh, mat),
            VideoSource::new(AssetRef::file(clip_id)).looped().muted(),
        ))
    };

    for _ in 0..40 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.video_status(screen), VideoStatus::Playing);

    let id = player.video_id(screen).unwrap();
    // Hardware decoding must keep the entire process allocation-free. For the
    // software fallback rav1d allocates per picture on its own workers. Measure
    // the frame thread separately while reporting the process total as well.
    if std::env::var("ENGINE_VIDEO_DECODE").is_ok_and(|v| v.trim() == "0") {
        assert_eq!(
            player.videos().decoder_kind(id),
            Some(engine_app::VideoDecoderKind::Software)
        );
        use std::time::{Duration, Instant};
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(1500) {
            player.frame(&mut game).unwrap();
        }
        let measured = Instant::now();
        let before = counting::allocations();
        let local = counting::local_allocations();
        let mut frames = 0;
        while frames < 240 || measured.elapsed() < Duration::from_millis(1200) {
            if player.frame(&mut game).unwrap().is_some() {
                frames += 1;
            }
        }
        let frame_allocs = counting::local_allocations() - local;
        let total = counting::allocations() - before;
        println!(
            "rav1d: {frame_allocs} frame-thread allocations, {total} process allocations in {frames} frames"
        );
        assert_eq!(
            frame_allocs, 0,
            "software video allocated on the frame thread"
        );
        assert_eq!(player.video_status(screen), VideoStatus::Playing);
    } else {
        counting::assert_steady_state(&mut player, &mut game);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
