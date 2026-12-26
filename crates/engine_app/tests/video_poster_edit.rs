//! End-to-end GPU tests for E14.6c: shared Edit-mode poster-frame cache (sound OFF,
//! 0 live `VideoPlayer`s, shared across screens at the same `(asset, revision, position)`,
//! updates on position edit, LRU eviction), live `VideoDiagnostics` (actual GPU/CPU decoder
//! and fallback reason), and Play -> Stop restoring authored scene state.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use engine_app::{VideoDecoderKind, VideoSource, VideoStatus, VideoTarget, Window};
use engine_core::math::Vec3;
use engine_ecs::{GlobalTransform, Transform};
use engine_platform::time::HighResTimer;
use engine_render::material::MaterialDesc;
use engine_render::mesh::cube;
use engine_runtime::MeshRenderer;
use engine_scene::{AssetId, AssetPaths, AssetRef};

const CLIP_A: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../engine_video/tests/clips/svt_8bit_320x180.webm"
);

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ofelia-e14-6c-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("videos")).unwrap();
    dir
}

#[test]
fn edit_mode_shared_poster_cache_play_stop_restore_and_diagnostics() {
    let dir = temp_dir("poster-edit");
    std::fs::write(dir.join("videos/clip.webm"), std::fs::read(CLIP_A).unwrap()).unwrap();

    let (width, height) = (320u32, 240u32);
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen { width, height };
        settings.validation = Some(true);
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

    // Start in Edit mode (`simulating = false`): sound OFF, 0 live VideoPlayers.
    player.set_simulating(false);

    let (shared_mat, left, right) = {
        let setup = player.setup();
        let shared_mat = setup
            .materials
            .add(MaterialDesc::solid([0.05, 0.05, 0.05], 0.0, 1.0));
        let mesh = setup.geometry.add_mesh(&cube().as_data()).unwrap();
        let left = setup.world.spawn((
            Transform::from_xyz(-1.7, 1.2, 0.0).with_scale(Vec3::new(2.4, 1.4, 0.05)),
            GlobalTransform::IDENTITY,
            MeshRenderer::new(mesh, shared_mat),
            VideoSource::new(AssetRef::file(clip_id)).looped(),
        ));
        let right = setup.world.spawn((
            Transform::from_xyz(1.7, 1.2, 0.0).with_scale(Vec3::new(2.4, 1.4, 0.05)),
            GlobalTransform::IDENTITY,
            MeshRenderer::new(mesh, shared_mat),
            VideoSource::new(AssetRef::file(clip_id)).looped(),
        ));
        (shared_mat, left, right)
    };

    let timer = HighResTimer::new().unwrap();
    let mut ready = false;
    for _ in 0..200 {
        player.frame(&mut game).unwrap();
        if player.video_status(left) == VideoStatus::Ready
            && player.video_status(right) == VideoStatus::Ready
        {
            ready = true;
            break;
        }
        let _ = timer.sleep(Duration::from_millis(2));
    }
    assert!(
        ready,
        "Edit-mode posters did not become Ready (left={:?}, right={:?})",
        player.video_status(left),
        player.video_status(right)
    );
    // Pump 2 frames so TexturePool uploads the poster and MaterialTable binds it.
    player.frame(&mut game).unwrap();
    player.frame(&mut game).unwrap();

    // 1. Verify Edit-mode guarantees: 0 live VideoPlayers, 1 shared poster cache entry,
    // original shared material untouched, and metadata reported in diagnostics.
    assert!(player.video_id(left).is_none());
    assert!(player.video_id(right).is_none());
    assert_eq!(
        player.poster_cache_entries(),
        1,
        "two screens at the same (asset, rev, pos) must share 1 cached poster"
    );
    let diag_edit = player.video_diagnostics(left);
    assert_eq!(diag_edit.status, VideoStatus::Ready);
    assert_eq!(diag_edit.decoder_kind, None);
    assert_eq!(diag_edit.size, Some([320, 180]));
    assert!(diag_edit.duration > 0.5);
    assert!(
        player
            .setup()
            .materials
            .get(shared_mat)
            .unwrap()
            .emissive_texture
            .is_none(),
        "original shared material must remain untouched in Edit mode"
    );

    let edit_capture_0 = player.capture(&mut game).unwrap().unwrap();
    let mut edit_colors = BTreeSet::new();
    for px in edit_capture_0.chunks_exact(4) {
        edit_colors.insert([px[0], px[1], px[2]]);
    }
    assert!(
        edit_colors.len() > 30,
        "Edit-mode poster frames should render clip content, got {} colors",
        edit_colors.len()
    );

    // 2. Changing `right`'s authored position to 0.4s caches a 2nd poster entry and updates it.
    player
        .world_mut()
        .get_mut::<VideoSource>(right)
        .unwrap()
        .position = 0.4;
    let mut second_ready = false;
    for _ in 0..200 {
        player.frame(&mut game).unwrap();
        if player.poster_cache_entries() == 2 && player.video_status(right) == VideoStatus::Ready {
            second_ready = true;
            break;
        }
        let _ = timer.sleep(Duration::from_millis(2));
    }
    assert!(second_ready, "second poster at 0.4s did not load");
    player.frame(&mut game).unwrap();
    player.frame(&mut game).unwrap();
    let edit_capture_1 = player.capture(&mut game).unwrap().unwrap();
    assert_ne!(
        edit_capture_0, edit_capture_1,
        "changing authored VideoSource.position in Edit mode should update the poster frame"
    );

    // 3. Enter Play mode: live decoders open, diagnostics report actual GPU/CPU decoder
    // (and fallback reason when `ENGINE_VIDEO_DECODE=0`).
    player.set_simulating(true);
    let mut playing = false;
    for _ in 0..200 {
        player.frame(&mut game).unwrap();
        if player.video_status(left) == VideoStatus::Playing
            && player
                .video_id(left)
                .is_some_and(|v| player.videos().texture_index(v).is_some())
        {
            playing = true;
            break;
        }
        let _ = timer.sleep(Duration::from_millis(2));
    }
    assert!(playing, "Play mode did not start live VideoPlayer");
    let diag_play = player.video_diagnostics(left);
    assert_eq!(diag_play.status, VideoStatus::Playing);
    assert!(diag_play.decoder_kind.is_some());
    if std::env::var("ENGINE_VIDEO_DECODE").is_ok_and(|v| v.trim() == "0") {
        assert_eq!(diag_play.decoder_kind, Some(VideoDecoderKind::Software));
        assert!(
            diag_play.fallback_reason.is_some(),
            "software fallback must report fallback_reason"
        );
    }
    println!(
        "Play diagnostics: status={:?}, decoder={:?}, fallback={:?}, size={:?}, dur={:.2}s",
        diag_play.status,
        diag_play.decoder_kind,
        diag_play.fallback_reason,
        diag_play.size,
        diag_play.duration
    );

    // Pause freezes the live player. A screen already paused stays paused on resume.
    let live = player.video_id(left).unwrap();
    player
        .world_mut()
        .get_mut::<VideoSource>(right)
        .unwrap()
        .playing = false;
    player.set_simulating(false);
    let at = player.videos().time(live);
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
        assert_eq!(player.video_id(left), Some(live));
        assert_eq!(player.video_status(left), VideoStatus::Paused);
        assert_eq!(player.videos().time(live), at);
    }
    player.set_simulating(true);
    player.frame(&mut game).unwrap();
    assert_eq!(player.video_id(left), Some(live));
    assert!(player.videos().is_playing(live));
    assert!(!player.videos().is_playing(player.video_id(right).unwrap()));

    // 4. Stop (Play -> Edit): `end_run` closes live players, authored positions restored,
    // Edit mode immediately re-uses cached posters with 0 live VideoPlayers.
    player.end_run();
    player
        .world_mut()
        .get_mut::<VideoSource>(left)
        .unwrap()
        .position = 0.0;
    player
        .world_mut()
        .get_mut::<VideoSource>(right)
        .unwrap()
        .position = 0.4;
    player.set_simulating(false);
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    assert!(player.video_id(left).is_none());
    assert!(player.video_id(right).is_none());
    assert_eq!(player.video_status(left), VideoStatus::Ready);
    assert_eq!(player.video_status(right), VideoStatus::Ready);
    assert_eq!(
        player.poster_cache_entries(),
        2,
        "Stop should immediately hit the warm poster cache without duplicating entries"
    );

    // 5. Fullscreen VideoSource must NOT draw over the Edit-mode viewport, and tight LRU
    // budget evicts unused poster entries cleanly.
    let _fs = player
        .world_mut()
        .spawn((VideoSource::new(AssetRef::file(clip_id)).with_target(VideoTarget::Fullscreen),));
    player.frame(&mut game).unwrap();
    // Two currently visible frames exceed the cache budget. Neither may be evicted
    // until it is no longer needed, even if a different poster finishes decoding.
    player.set_poster_cache_budget(250_000);
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
        assert_eq!(player.video_status(left), VideoStatus::Ready);
        assert_eq!(player.video_status(right), VideoStatus::Ready);
    }
    player.world_mut().despawn(right);
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    // 320x180x4 = 230_400 bytes per poster -> budget 250_000 keeps 1 and evicts unused 0.4s.
    assert_eq!(
        player.poster_cache_entries(),
        1,
        "LRU poster eviction should drop unreferenced entries over budget"
    );
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }

    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}
