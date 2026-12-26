//! Repeated live-world churn and real Play/Stop in one isolated test process.
//! Count live Rust bytes and RHI allocations, never allocator reservations or OS working set.
#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Brush, Game, Player, PlayerSettings, Sprite, TileMap, Window};
use engine_core::alloc::{EngineAllocator, heap_stats};
use engine_ecs::{Transform, World};
use engine_editor::{EditorGame, EditorOverlay};
use engine_runtime::{Animator, Camera};
use engine_scene::{AnimGraphFile, AssetId, AssetRef, Name, SceneId, SceneRegistry, find_named};
use std::fs;

#[global_allocator]
static HEAP: EngineAllocator = EngineAllocator::new();

struct Still;
impl Game for Still {
    fn tick(&mut self, _: &mut World, _: f32) {}
}

#[derive(Clone, Copy, Debug, Default)]
struct Live {
    rust: usize,
    gpu_bytes: u64,
    gpu_allocations: u32,
}

fn sample(player: &Player) -> Live {
    let mut live = Live::default();
    for heap in player.allocator().heap_stats() {
        live.gpu_bytes += heap.allocated_bytes + heap.dedicated_bytes;
        live.gpu_allocations += heap.allocations + heap.dedicated_allocations;
    }
    // The engine counts Rust heap bytes only in debug builds.
    live.rust = heap_stats().map_or(0, |h| h.allocated);
    live
}

fn frame(player: &mut Player, game: &mut EditorGame<Still>, overlay: &mut EditorOverlay) {
    player.frame_overlaid(game, Some(overlay)).unwrap();
    player.set_view_rect(game.view_rect());
    game.sync_assets(player);
}

fn check(phase: &str, samples: &[Live]) {
    println!("{phase}: {samples:?}");
    // Allow bounded history and UI buffers to grow after warm-up. Even a single
    // abandoned wave of 64 populated chunks retains at least 256 KiB.
    let base = samples[0];
    for live in &samples[1..] {
        assert!(
            live.rust <= base.rust + 128 * 1024,
            "{phase}: {base:?} -> {live:?}"
        );
        assert!(
            live.gpu_allocations <= base.gpu_allocations && live.gpu_bytes <= base.gpu_bytes,
            "{phase}: {base:?} -> {live:?}"
        );
    }
}

#[test]
fn memory_stabilizes_across_entity_churn_and_play_sessions() {
    let root = std::env::temp_dir().join(format!(
        "ofelia-memory-{}-{}",
        std::process::id(),
        AssetId::new().as_u128()
    ));
    fs::create_dir(&root).unwrap();
    let mut scene = World::new();
    scene.spawn((SceneId::new(), Name::new("temporary"), Transform::IDENTITY));
    let mut text = String::new();
    engine_scene::save(&mut scene, &SceneRegistry::from_program(), &mut text).unwrap();
    fs::write(root.join("extra.scene"), text).unwrap();
    let settings = PlayerSettings {
        window: Window::Offscreen {
            width: 800,
            height: 480,
        },
        project: Some(root.clone()),
        process_setup: false,
        pipeline_cache: Some(None),
        warm_up: false,
        ..PlayerSettings::default()
    };
    let mut player = match Player::new(&settings) {
        Ok(p) => p,
        Err(e) if !std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1") => {
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to require GPU): {e}");
            fs::remove_dir_all(root).unwrap();
            return;
        }
        Err(e) => panic!("GPU required: {e}"),
    };
    player.world_mut().spawn((
        SceneId::new(),
        Transform::IDENTITY,
        Camera::pixel_art([320, 240], 16.0),
    ));
    let (mut game, mut overlay) =
        engine_editor::editor(&mut player, &settings, |_| Ok(Still)).unwrap();
    player.set_frame_time(Some(1.0 / 60.0));
    player.device().wait_for_pipeline_warm_up();
    // Some editor services refresh on wall time even with fixed simulation ticks.
    // Exercise at least one full second before measuring either lifetime scenario.
    let start = std::time::Instant::now();
    for i in 1.. {
        frame(&mut player, &mut game, &mut overlay);
        if i >= 5 && start.elapsed() >= std::time::Duration::from_millis(1200) {
            break;
        }
    }
    assert!(game.run_command(player.world_mut(), "play.where"));
    let initial = player.world().len();
    let graph = AssetId::new();
    let image = AssetRef::file(AssetId::new());
    let mut ids = Vec::with_capacity(1024 + 32);
    const WARM_UP: usize = 4;
    // Longer trend check on demand. Keep the same memory bounds after warm-up.
    let samples = if std::env::var("ENGINE_MEMORY_SOAK").as_deref() == Ok("1") {
        96
    } else {
        9
    };
    let mut churn = vec![Live::default(); samples];
    let mut sessions = vec![Live::default(); samples];
    for cycle in 0..WARM_UP + samples {
        assert!(game.run_command(player.world_mut(), "play.play"));
        frame(&mut player, &mut game, &mut overlay);
        assert!(game.playing());
        player.load_scene("extra.scene").unwrap();
        assert!(find_named(player.world_mut(), "temporary").is_some());
        player
            .assets_mut()
            .set_anim_graph(graph, Some(&AnimGraphFile::default()));
        let in_play = player.world().len();
        // Keep the same world alive between waves so Stop cannot hide abandoned entries.
        for wave in 0..if cycle == 0 { WARM_UP + samples } else { 1 } {
            // Fresh tints across waves and Play sessions expose materials retained
            // after the last mesh that used them was retired.
            for i in 0..32 {
                let batch = if cycle == 0 {
                    wave
                } else {
                    WARM_UP + samples + cycle - 1
                };
                let serial = batch * 32 + i;
                let brush = Brush {
                    collides: false,
                    tint: [serial as f32 / 8192.0, 0.5, 0.5, 1.0],
                    ..Brush::default()
                };
                ids.push(player.world_mut().spawn((Transform::IDENTITY, brush)));
            }
            for i in 0..1024 {
                let e = player.world_mut().spawn((
                    Sprite::new(image),
                    Animator {
                        graph: AssetRef::file(graph),
                        ..Animator::default()
                    },
                ));
                if i < 64 {
                    let mut map = TileMap::default();
                    map.set(0, 0, Some("k2:0,3"));
                    player.world_mut().insert(e, map);
                }
                ids.push(e);
            }
            frame(&mut player, &mut game, &mut overlay);
            assert_eq!(player.blockout().meshes(), 32);
            for e in ids.drain(..) {
                assert!(player.world_mut().despawn(e));
            }
            frame(&mut player, &mut game, &mut overlay);
            assert_eq!(player.world().len(), in_play);
            assert_eq!(player.blockout().meshes(), 0);
            if cycle == 0 && wave >= WARM_UP {
                churn[wave - WARM_UP] = sample(&player);
            }
        }
        assert!(game.run_command(player.world_mut(), "play.stop"));
        for _ in 0..3 {
            frame(&mut player, &mut game, &mut overlay);
        }
        assert!(!game.playing());
        assert_eq!(player.world().len(), initial);
        assert!(find_named(player.world_mut(), "temporary").is_none());
        if cycle >= WARM_UP {
            sessions[cycle - WARM_UP] = sample(&player);
        }
    }
    overlay.destroy(&mut player).unwrap();
    drop(game);
    drop(player);
    fs::remove_dir_all(root).unwrap();
    check("entity churn", &churn);
    check("scene load + Play/Stop", &sessions);
}
