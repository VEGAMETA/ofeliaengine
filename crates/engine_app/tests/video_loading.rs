//! End-to-end GPU tests for E14.6a: asynchronous WebM preparation, shared clip cache,
//! independent playback states, cancellation during load, hot-reload generation check,
//! decoder kind + fallback diagnostics, and shared MT-10 CPU software decode thread budget.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

mod common;

use std::sync::Arc;

use engine_app::{PreparedVideo, VideoDecoderKind, VideoDesc, VideoLoadStatus, Window};
use engine_scene::{AssetId, AssetPaths, AssetRef};

const CLIP: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../engine_video/tests/clips/svt_8bit_320x180.webm"
);

#[test]
fn async_prepare_shared_cache_independent_playback_cancel_and_hot_reload() {
    let dir = std::env::temp_dir().join(format!("ofelia-e14-6a-video-load-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("videos")).unwrap();
    let clip_bytes = std::fs::read(CLIP).unwrap();
    std::fs::write(dir.join("videos/clip.webm"), &clip_bytes).unwrap();

    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 160,
            height: 120,
        };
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

    // Cancelling the first waiter must not cancel the shared preparation.
    let first = player
        .open_video_asset(AssetRef::file(clip_id), VideoDesc::default())
        .unwrap();
    let v1 = player
        .open_video_asset(
            AssetRef::file(clip_id),
            VideoDesc {
                sound: false,
                looping: true,
                ..VideoDesc::default()
            },
        )
        .unwrap();
    assert_eq!(player.videos().status(v1), Some(VideoLoadStatus::Loading));

    let sibling = player
        .open_video_asset(
            AssetRef::file(clip_id),
            VideoDesc {
                sound: false,
                autoplay: false,
                ..VideoDesc::default()
            },
        )
        .unwrap();
    player.videos_mut().close(first);

    // Also test immediate cancellation while loading (must not crash or leak).
    let cancel_id = AssetId::new();
    let mut cancel_paths = AssetPaths::new();
    cancel_paths.insert(AssetRef::file(cancel_id), String::from("videos/clip.webm"));
    player.assets_mut().add_paths(&cancel_paths);
    let cancelled = player
        .open_video_asset(
            AssetRef::file(cancel_id),
            VideoDesc {
                sound: false,
                ..VideoDesc::default()
            },
        )
        .unwrap();
    player.videos_mut().close(cancelled);
    let stale = player
        .open_video_asset(AssetRef::file(cancel_id), VideoDesc::default())
        .unwrap();
    player.invalidate_video_asset(cancel_id);
    assert_eq!(player.videos().status(stale), Some(VideoLoadStatus::Failed));
    player.videos_mut().close(stale);

    // Pump frames until v1 finishes background preparation and opens on the GPU.
    for _ in 0..40 {
        player.frame(&mut game).unwrap();
        if player.videos().status(v1) == Some(VideoLoadStatus::Open)
            && player.videos().texture_index(v1).is_some()
        {
            break;
        }
    }
    assert_eq!(
        player.videos().status(v1),
        Some(VideoLoadStatus::Open),
        "v1 error: {:?}",
        player.videos().error(v1)
    );
    assert!(player.videos().texture_index(v1).is_some());
    assert_eq!(player.videos().cache_entries(), 1);
    let prep1 = Arc::clone(player.videos().prepared(v1).unwrap());
    assert!(Arc::ptr_eq(
        &prep1,
        player.videos().prepared(sibling).unwrap()
    ));
    assert!(!player.videos().is_playing(sibling));
    assert!(player.videos().status(first).is_none());
    player.videos_mut().close(sibling);
    let kind1 = player.videos().decoder_kind(v1).unwrap();
    println!(
        "v1 opened: decoder={kind1:?}, fallback={:?}, size={:?}, cache_bytes={}",
        player.videos().fallback_reason(v1),
        prep1.size(),
        player.videos().cache_bytes()
    );
    if std::env::var("ENGINE_VIDEO_DECODE").is_ok_and(|v| v.trim() == "0") {
        assert_eq!(kind1, VideoDecoderKind::Software);
        assert!(
            player
                .videos()
                .fallback_reason(v1)
                .is_some_and(|r| r.contains("ENGINE_VIDEO_DECODE=0")),
            "expected ENGINE_VIDEO_DECODE=0 reason, got {:?}",
            player.videos().fallback_reason(v1)
        );
    }

    // 2. Open v2 for the SAME asset -> cache hit shares immutable data & index,
    // while keeping completely independent playback state (paused at t=0.4s).
    let v2 = player
        .open_video_asset(
            AssetRef::file(clip_id),
            VideoDesc {
                autoplay: false,
                sound: false,
                ..VideoDesc::default()
            },
        )
        .unwrap();
    player.videos_mut().seek(v2, 0.4);
    for _ in 0..15 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.videos().status(v2), Some(VideoLoadStatus::Open));
    let prep2 = Arc::clone(player.videos().prepared(v2).unwrap());
    assert!(
        Arc::ptr_eq(prep1.data(), prep2.data()),
        "same clip must share immutable bytes"
    );
    assert!(
        Arc::ptr_eq(prep1.units(), prep2.units()),
        "same clip must share immutable FileIndex units"
    );
    assert!(player.videos().is_playing(v1));
    assert!(!player.videos().is_playing(v2));
    assert!(
        (player.videos().time(v2).unwrap() - 0.4).abs() < 0.05,
        "v2 should stay paused near 0.4s, got {:?}",
        player.videos().time(v2)
    );

    // 3. Hot reload invalidation bumps revision, evicts old cache entry, and reloads fresh data.
    let new_rev = player.invalidate_video_asset(clip_id);
    assert_eq!(new_rev, 1);
    assert_eq!(player.videos().cache_entries(), 0);
    let v3 = player
        .open_video_asset(
            AssetRef::file(clip_id),
            VideoDesc {
                sound: false,
                ..VideoDesc::default()
            },
        )
        .unwrap();
    for _ in 0..40 {
        player.frame(&mut game).unwrap();
        if player.videos().status(v3) == Some(VideoLoadStatus::Open) {
            break;
        }
    }
    assert_eq!(player.videos().status(v3), Some(VideoLoadStatus::Open));
    let prep3 = Arc::clone(player.videos().prepared(v3).unwrap());
    assert!(
        !Arc::ptr_eq(prep1.data(), prep3.data()),
        "hot-reloaded asset must load fresh PreparedVideo"
    );

    player.videos_mut().close(v1);
    player.videos_mut().close(v2);
    player.videos_mut().close(v3);
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_software_videos_respect_shared_cpu_thread_budget() {
    let Some((mut player, mut game)) = common::player_with(|settings| {
        settings.window = Window::Offscreen {
            width: 160,
            height: 120,
        };
        settings.validation = Some(true);
        settings.video_decode = false;
    }) else {
        return;
    };
    player.videos_mut().set_software_thread_budget(4);
    let bytes: Arc<[u8]> = std::fs::read(CLIP).unwrap().into();
    let prepared = Arc::new(PreparedVideo::prepare(bytes).unwrap());

    // Open 4 concurrent software players simultaneously with auto thread budgeting (threads=0).
    let ids: Vec<_> = (0..4)
        .map(|_| {
            player.videos_mut().open_prepared(
                Arc::clone(&prepared),
                VideoDesc {
                    gpu: false,
                    sound: false,
                    looping: true,
                    threads: 0,
                    ..VideoDesc::default()
                },
            )
        })
        .collect();
    for _ in 0..25 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.videos().active_software_decoders(), 4);
    let total_threads = player.videos().total_software_threads();
    println!("4 concurrent software videos total rav1d threads: {total_threads} (budget=4)");
    assert!(
        total_threads <= 4,
        "shared CPU decode budget exceeded: {total_threads} > 4"
    );
    for &id in &ids {
        assert_eq!(
            player.videos().decoder_kind(id),
            Some(VideoDecoderKind::Software)
        );
        assert!(
            player.videos().fallback_reason(id).is_some(),
            "software fallback must report a reason"
        );
        assert!(
            player.videos().texture_index(id).is_some(),
            "every concurrent software clip should decode frames"
        );
    }

    for id in ids {
        player.videos_mut().close(id);
    }
    for _ in 0..4 {
        player.frame(&mut game).unwrap();
    }
    assert_eq!(player.videos().active_software_decoders(), 0);
    let report = player.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}
