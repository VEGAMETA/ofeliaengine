//! ADR 0107 §8 / E14.1: steady-state editor frames allocate zero heap memory both with the
//! Profiler panel closed and with the Profiler panel open (all 240 bars filled, `note_frame`
//! recording CPU/GPU/physics every frame, across all sub-tabs).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_app::{Game, Player, PlayerSettings, Window};
use engine_ecs::{Transform, World};
use engine_platform::window::{WindowEvent, WindowEventKind, WindowId};
use engine_scene::{AssetId, Name, SaveOptions, SceneId, SceneRegistry, save_with};
use std::alloc::{GlobalAlloc, Layout, System};
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

struct NoGame;

impl Game for NoGame {
    fn tick(&mut self, _world: &mut World, _dt: f32) {}
}

struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static TRACES: Mutex<Vec<Backtrace>> = Mutex::new(Vec::new());
const TRACED: usize = 32;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
}

fn count() {
    let counting = COUNTING.try_with(Cell::get).unwrap_or(false);
    let capturing = CAPTURING.try_with(Cell::get).unwrap_or(true);
    if !counting || capturing {
        return;
    }
    if ALLOCATIONS.fetch_add(1, Ordering::Relaxed) < TRACED {
        CAPTURING.with(|c| c.set(true));
        let trace = Backtrace::force_capture();
        if let Ok(mut traces) = TRACES.lock() {
            traces.push(trace);
        }
        CAPTURING.with(|c| c.set(false));
    }
}

// SAFETY: forwards directly to System while counting allocations on the test thread.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: same contract as caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as caller.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: same contract as caller.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn dump_traces(label: &str, count: usize) {
    if count == 0 {
        return;
    }
    if let Ok(mut traces) = TRACES.lock() {
        for (k, trace) in traces.drain(..).enumerate() {
            let text = trace.to_string();
            let lines: Vec<&str> = text.lines().map(str::trim).collect();
            let mut ours = Vec::new();
            for (i, l) in lines.iter().enumerate() {
                if l.contains(": engine_") && !l.contains("profiler_zero_alloc") {
                    let symbol = l.split(": ").nth(1).unwrap_or(l);
                    let at = lines
                        .get(i + 1)
                        .filter(|n| n.starts_with("at "))
                        .and_then(|n| n.rsplit(['\\', '/']).next())
                        .unwrap_or("");
                    ours.push(format!("{symbol} @ {at}"));
                    if ours.len() == 4 {
                        break;
                    }
                }
            }
            println!("[{label}] allocation {}: {}", k + 1, ours.join(" <- "));
        }
    }
}

#[test]
fn profiler_panel_closed_and_open_allocate_zero_in_steady_state() {
    let dir = std::env::temp_dir().join(format!("ofelia-profiler-alloc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut world = World::new();
    for i in 0..8 {
        world.spawn((
            SceneId::new(),
            Name::new(format!("Item {i}")),
            Transform::from_xyz(i as f32, 0.0, 0.0),
        ));
    }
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
        title: String::from("profiler zero alloc"),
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
            println!("skipping (set ENGINE_REQUIRE_GPU=1 to require GPU): {e}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    };
    let (mut game, mut overlay) =
        engine_editor::editor(&mut player, &settings, |_| Ok(NoGame)).unwrap();
    player.set_frame_time(Some(1.0 / 60.0));

    let spots = [(640, 360), (700, 300), (640, 620), (400, 620)];
    let step = |n: usize,
                player: &mut Player,
                game: &mut engine_editor::EditorGame<NoGame>,
                overlay: &mut engine_editor::EditorOverlay| {
        let (x, y) = spots[n % spots.len()];
        game.event(&WindowEvent {
            window: WindowId(0),
            time: std::time::Instant::now(),
            kind: WindowEventKind::CursorMoved { x, y },
        });
        if let Some(report) = player.frame_overlaid(game, Some(overlay)).unwrap() {
            game.note_frame(&report, player);
        }
        player.set_view_rect(game.view_rect());
        game.sync_assets(player);
    };

    // 1. Profiler CLOSED: warm up past 240 frames so ring buffer wraps, then measure 120 frames.
    for n in 0..260 {
        step(n, &mut player, &mut game, &mut overlay);
    }
    ALLOCATIONS.store(0, Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    let closed_start = std::time::Instant::now();
    for n in 0..120 {
        step(n, &mut player, &mut game, &mut overlay);
    }
    let closed_ms = closed_start.elapsed().as_secs_f64() * 1e3 / 120.0;
    COUNTING.with(|c| c.set(false));
    println!(
        "Profiler 240-frame ring buffer footprint: {} bytes ({:.1} KiB)",
        engine_editor::PROFILER_RING_BYTES,
        engine_editor::PROFILER_RING_BYTES as f64 / 1024.0
    );
    let closed_allocs = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{closed_allocs} allocations in 120 frames with Profiler CLOSED ({closed_ms:.3} ms/frame)"
    );
    dump_traces("closed", closed_allocs);

    // 2. Profiler OPEN: warm up all 5 sub-tabs so RowBuf & text cache reach steady state.
    assert!(game.run_command(player.world_mut(), "view.profiler"));
    for tab in 0..5 {
        game.set_profiler_tab(tab);
        for n in 0..30 {
            step(n, &mut player, &mut game, &mut overlay);
        }
    }
    // Warm up on All tab past a full 240-frame ring + audio/script intervals.
    game.set_profiler_tab(0);
    for n in 0..60 {
        step(n, &mut player, &mut game, &mut overlay);
    }

    ALLOCATIONS.store(0, Ordering::Relaxed);
    COUNTING.with(|c| c.set(true));
    let open_start = std::time::Instant::now();
    for tab in 0..5 {
        game.set_profiler_tab(tab);
        for n in 0..24 {
            step(n, &mut player, &mut game, &mut overlay);
        }
    }
    let open_ms = open_start.elapsed().as_secs_f64() * 1e3 / 120.0;
    COUNTING.with(|c| c.set(false));
    let open_allocs = ALLOCATIONS.load(Ordering::Relaxed);
    println!(
        "{open_allocs} allocations in 120 frames with Profiler OPEN (all 5 tabs, {open_ms:.3} ms/frame)"
    );
    dump_traces("open", open_allocs);

    overlay.destroy(&mut player).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(closed_allocs, 0, "allocations with Profiler closed");
    assert_eq!(open_allocs, 0, "allocations with Profiler open");
}
